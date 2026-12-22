//! Byte-preserving, bounded process references to a validated build cache.
//!
//! `ps` supplies PID enumeration and conservative hints only. It is never parsed
//! as argv. Native byte argument-token supersets/cwd snapshots are bound to PID
//! birth before and after the reads. This is an observation, not exclusion of future process/argument races.
use super::{GuardDisposition, GuardFailure};
use serde::Serialize;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_PS_BYTES: usize = 16 * 1024 * 1024;
const MAX_PIDS: usize = 32_768;
const MAX_ARG_BYTES: usize = 8 * 1024 * 1024;
const MAX_ARGS: usize = 32_768;
const INSPECTION_TIME: Duration = Duration::from_secs(3);
const COVERAGE: &str = "bounded ps-enumerated PID/birth and repeated vnode-identity-bound cwd with byte argument-token supersets including kernel executable; leading empty argv may add environment tokens; wholly foreign UIDs or verified setuid-root login/ps without relevant hints are outside byte-argument provenance; proven unrelated missing cwd permits absolute operands and conservative relative hints only; kernel-identified mixed-root loginwindow with unrelated cwd may lack argv; existing global command/open-path guards remain required; this is an observation, not exclusion of future changes";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Observation {
    pub enumerated_pids: u64,
    pub inspected_current_user: u64,
    pub outside_user_provenance: u64,
    pub disappeared_pids: u64,
    pub retried_pids: u64,
    pub path_operands: u64,
    pub unlinked_unrelated_cwd: u64,
    pub system_argv_unavailable: u64,
    pub non_path_tokens_excluded: u64,
    pub coverage_boundary: &'static str,
}
impl Default for Observation {
    fn default() -> Self {
        Self {
            enumerated_pids: 0,
            inspected_current_user: 0,
            outside_user_provenance: 0,
            disappeared_pids: 0,
            retried_pids: 0,
            path_operands: 0,
            unlinked_unrelated_cwd: 0,
            system_argv_unavailable: 0,
            non_path_tokens_excluded: 0,
            coverage_boundary: COVERAGE,
        }
    }
}
fn unavailable(message: &str) -> GuardFailure {
    GuardFailure {
        disposition: GuardDisposition::InspectionUnavailable,
        message: format!("Process reference inspection unavailable; retained: {message}"),
    }
}
fn pid_unavailable(pid: i32, stage: &str) -> GuardFailure {
    // PID and fixed stage are bounded diagnostics; no command/argument/path data.
    unavailable(&format!("pid={pid} stage={stage}"))
}
fn active(message: &str) -> GuardFailure {
    GuardFailure {
        disposition: GuardDisposition::ObservedActive,
        message: format!("Live process references selected build cache; retained: {message}"),
    }
}

struct Provenance {
    root: PathBuf,
    target: PathBuf,
    owner: PathBuf,
    cargo: bool,
}
impl Provenance {
    fn load(kind: &str, root: &Path) -> Result<Self, GuardFailure> {
        let cargo = kind == "rust_target";
        let target_name = if cargo { "target" } else { "go-build" };
        let root =
            fs::canonicalize(root).map_err(|_| unavailable("cache identity cannot be resolved"))?;
        let target = root
            .ancestors()
            .find(|p| p.file_name() == Some(OsStr::new(target_name)))
            .ok_or_else(|| unavailable("no recognizable build cache ancestor"))?
            .to_path_buf();
        let parent = target
            .parent()
            .ok_or_else(|| unavailable("cache owner has no parent"))?;
        let ordinary_manifest = |directory: &Path, names: &[&str]| -> Result<bool, GuardFailure> {
            let mut found = false;
            for name in names {
                match fs::symlink_metadata(directory.join(name)) {
                    Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                        found = true
                    }
                    Ok(_) => return Err(unavailable("cache owner manifest is not ordinary")),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(unavailable("cache owner manifest inspection failed")),
                }
            }
            Ok(found)
        };
        let owner = if cargo {
            if !ordinary_manifest(parent, &["Cargo.toml"])? {
                return Err(unavailable("Cargo target owner manifest unavailable"));
            }
            parent.to_path_buf()
        } else {
            super::go_cache_owner(&target)
                .map_err(|error| unavailable(&error))?
                .0
        };
        Ok(Self {
            root,
            target,
            owner,
            cargo,
        })
    }
    fn relative_cache_hint(&self, bytes: &[u8]) -> bool {
        contains(bytes, if self.cargo { b"target/" } else { b"go-build/" })
    }
    fn references(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
            || (self.root.starts_with(path) && path.starts_with(&self.target))
    }
    fn hint(&self, bytes: &[u8]) -> bool {
        contains(bytes, self.root.as_os_str().as_bytes())
            || contains(bytes, self.target.as_os_str().as_bytes())
            || contains(bytes, self.owner.as_os_str().as_bytes())
    }
}
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Birth {
    sec: u64,
    usec: u64,
    uids: [u32; 3],
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum InspectError {
    Gone,
    Unavailable,
    PermissionDenied,
    UnlinkedCwd { path: PathBuf, dev: u64, ino: u64 },
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkingDirectory {
    path: PathBuf,
    dev: u64,
    ino: u64,
}
fn metadata_device(metadata: &fs::Metadata) -> u64 {
    // Darwin's proc vnode device is u32, while stat's signed dev_t can be
    // sign-extended by MetadataExt. Compare the same native 32 device bits.
    #[cfg(target_os = "macos")]
    {
        metadata.dev() as u32 as u64
    }
    #[cfg(not(target_os = "macos"))]
    {
        metadata.dev()
    }
}
fn bind_working_directory(
    path: &Path,
    dev: u64,
    ino: u64,
    confirm_unlinked: impl FnOnce() -> bool,
) -> Result<WorkingDirectory, InspectError> {
    if !path.is_absolute() || ino == 0 {
        return Err(InspectError::Unavailable);
    }
    let (canonical, metadata) = match fs::canonicalize(path)
        .and_then(|canonical| fs::metadata(&canonical).map(|metadata| (canonical, metadata)))
    {
        Ok(pair) => pair,
        Err(error)
            if error.raw_os_error() == Some(libc::ENOENT) && dev != 0 && confirm_unlinked() =>
        {
            return Err(InspectError::UnlinkedCwd {
                path: path.to_path_buf(),
                dev,
                ino,
            });
        }
        Err(_) => return Err(InspectError::Unavailable),
    };
    if !metadata.is_dir() || metadata_device(&metadata) != dev || metadata.ino() != ino {
        return Err(InspectError::Unavailable);
    }
    Ok(WorkingDirectory {
        path: canonical,
        dev,
        ino,
    })
}
trait Inspector {
    fn birth(&mut self, pid: i32) -> Result<Birth, InspectError>;
    fn cwd(&mut self, pid: i32) -> Result<WorkingDirectory, InspectError>;
    fn argv(&mut self, pid: i32) -> Result<Vec<OsString>, InspectError>;
    fn executable_path(&mut self, _pid: i32) -> Result<OsString, InspectError> {
        Err(InspectError::Unavailable)
    }
    fn has_platform_identity(&mut self, _pid: i32, _signed_id: &[u8]) -> bool {
        false
    }
    fn is_system_loginwindow(&mut self, _pid: i32) -> bool {
        false
    }
}
const SYSTEM_LOGIN: &[u8] = b"/usr/bin/login";
const SYSTEM_PS: &[u8] = b"/bin/ps";

struct PidHint {
    pid: i32,
    uids: [u32; 3],
    relevant: bool,
    relative_cache_hint: bool,
    setuid_signing_id_hint: Option<&'static [u8]>,
}
fn enumerate(ps: &[u8], provenance: &Provenance) -> Result<Vec<PidHint>, GuardFailure> {
    if ps.len() > MAX_PS_BYTES {
        return Err(unavailable("PID enumeration byte limit"));
    }
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for line in ps.split(|b| *b == b'\n') {
        let line = line.trim_ascii_start();
        if line.is_empty() {
            continue;
        }
        let mut fields = line
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty());
        let pid = fields
            .next()
            .filter(|field| field.iter().all(u8::is_ascii_digit))
            .and_then(|field| std::str::from_utf8(field).ok())
            .and_then(|field| field.parse::<i32>().ok())
            .filter(|pid| *pid >= 0)
            .ok_or_else(|| unavailable("invalid PID enumeration"))?;
        let mut uids = [0u32; 3];
        for uid in &mut uids {
            let raw = fields
                .next()
                .ok_or_else(|| unavailable("missing structured process UID"))?;
            if !raw.iter().all(u8::is_ascii_digit) {
                return Err(unavailable("invalid structured process UID"));
            }
            *uid = std::str::from_utf8(raw)
                .ok()
                .and_then(|field| field.parse::<u32>().ok())
                .ok_or_else(|| unavailable("invalid structured process UID"))?;
        }
        let comm = fields
            .next()
            .ok_or_else(|| unavailable("missing structured process command"))?;
        // ucomm is the kernel's short name, not a path. When argv is
        // unavailable Darwin ps can print a parenthesized short name.
        let setuid_signing_id_hint: Option<&'static [u8]> = match (comm, fields.next()) {
            (b"login", Some(SYSTEM_LOGIN | b"login" | b"(login)")) => Some(b"com.apple.login\0"),
            (b"ps", Some(SYSTEM_PS | b"ps" | b"(ps)")) => Some(b"com.apple.ps\0"),
            _ => None,
        };
        if !seen.insert(pid) {
            return Err(unavailable("duplicate PID enumeration"));
        }
        if result.len() >= MAX_PIDS {
            return Err(unavailable("PID enumeration count limit"));
        }
        result.push(PidHint {
            pid,
            uids,
            relevant: provenance.hint(line),
            relative_cache_hint: provenance.relative_cache_hint(line),
            setuid_signing_id_hint,
        });
    }
    if result.is_empty() {
        return Err(unavailable("empty PID enumeration"));
    }
    Ok(result)
}

pub(super) fn check(
    kind: &str,
    root: &Path,
    ps_output: &[u8],
) -> Result<Observation, GuardFailure> {
    let provenance = Provenance::load(kind, root)?;
    #[cfg(target_os = "macos")]
    {
        let mut inspector = Native::new()?;
        inspect(&provenance, ps_output, &mut inspector)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (provenance, ps_output);
        Err(unavailable(
            "native byte argv/cwd inspection requires macOS",
        ))
    }
}

fn inspect(
    provenance: &Provenance,
    ps_output: &[u8],
    inspector: &mut impl Inspector,
) -> Result<Observation, GuardFailure> {
    inspect_for_user(
        provenance,
        ps_output,
        inspector,
        unsafe { libc::getuid() },
        unsafe { libc::geteuid() },
    )
}

fn inspect_for_user(
    provenance: &Provenance,
    ps_output: &[u8],
    inspector: &mut impl Inspector,
    uid: u32,
    euid: u32,
) -> Result<Observation, GuardFailure> {
    let started = Instant::now();
    let pids = enumerate(ps_output, provenance)?;
    let mut observation = Observation {
        enumerated_pids: pids.len() as u64,
        ..Observation::default()
    };
    let own_uid = |observed| observed == uid || observed == euid;
    for hint in pids {
        if started.elapsed() > INSPECTION_TIME {
            return Err(unavailable("native snapshot time limit"));
        }
        if hint.pid == std::process::id() as i32 {
            continue;
        }
        if !own_uid(hint.uids[0]) {
            let mixed_uid = hint.uids[1..].iter().copied().any(own_uid);
            if hint.relevant || (mixed_uid && hint.relative_cache_hint) {
                return Err(pid_unavailable(hint.pid, "foreign_uid_owner_hint"));
            }
            // A current real or saved UID can still imply a consumer. Only
            // the named macOS utilities are exempt, after checking identity.
            if !mixed_uid
                || (hint.uids[0] == 0
                    && match inspector.executable_path(hint.pid) {
                        Ok(path) => matches!(path.as_bytes(), SYSTEM_LOGIN | SYSTEM_PS),
                        // The ps command word may be supplied by the target.
                        // Corroborate an exact row with the kernel's platform
                        // signature identity before bypassing native argv.
                        Err(InspectError::PermissionDenied) => hint
                            .setuid_signing_id_hint
                            .is_some_and(|id| inspector.has_platform_identity(hint.pid, id)),
                        Err(_) => false,
                    })
            {
                observation.outside_user_provenance += 1;
                continue;
            }
        }
        let mut complete = false;
        for attempt in 0..2 {
            let before = match inspector.birth(hint.pid) {
                Ok(birth) => birth,
                Err(InspectError::Gone) => {
                    observation.disappeared_pids += 1;
                    complete = true;
                    break;
                }
                Err(_) => {
                    // Ownership is unknown, so an unreadable PID cannot silently
                    // become an unrelated-user exception.
                    return Err(pid_unavailable(hint.pid, "ownership_birth"));
                }
            };
            if before.uids != hint.uids {
                // Observed current-user provenance changed between PS and native
                // inspection. Retain rather than reclassifying an unreadable or
                // reused PID as foreign.
                return Err(pid_unavailable(hint.pid, "ownership_changed_since_ps"));
            }
            let cwd = inspector.cwd(hint.pid);
            let argv = inspector.argv(hint.pid);
            let system_candidate = matches!(argv, Err(InspectError::PermissionDenied))
                && before.uids == [uid, 0, 0]
                && uid != 0
                && !hint.relevant
                && !hint.relative_cache_hint
                && inspector.is_system_loginwindow(hint.pid);
            let cwd_after = inspector.cwd(hint.pid);
            let system_loginwindow = system_candidate && inspector.is_system_loginwindow(hint.pid);
            let after = inspector.birth(hint.pid);
            match after {
                Err(InspectError::Gone) => {
                    observation.disappeared_pids += 1;
                    complete = true;
                    break;
                }
                Ok(after) if after != before => {
                    if attempt == 0 {
                        observation.retried_pids += 1;
                        continue;
                    }
                    return Err(pid_unavailable(hint.pid, "identity_churn"));
                }
                Err(_) => {
                    return Err(pid_unavailable(hint.pid, "birth_recheck"));
                }
                _ => {}
            }
            // Compare both vnode snapshots including ENOENT and the original
            // byte path. An unavailable read is not a stable missing CWD.
            if !matches!(cwd, Ok(_) | Err(InspectError::UnlinkedCwd { .. })) {
                return Err(pid_unavailable(hint.pid, "cwd_identity"));
            }
            if !matches!(cwd_after, Ok(_) | Err(InspectError::UnlinkedCwd { .. })) {
                return Err(pid_unavailable(hint.pid, "cwd_recheck"));
            }
            if cwd_after != cwd {
                if attempt == 0 {
                    observation.retried_pids += 1;
                    continue;
                }
                return Err(pid_unavailable(hint.pid, "cwd_churn"));
            }
            let cwd_path = match &cwd {
                Ok(cwd) if cwd.path.is_absolute() => Some(cwd.path.as_path()),
                Err(InspectError::UnlinkedCwd { path, dev, ino })
                    if !hint.relevant
                        && !hint.relative_cache_hint
                        && unrelated_unlinked_cwd(provenance, path, *dev, *ino, started) =>
                {
                    None
                }
                _ => return Err(pid_unavailable(hint.pid, "cwd_identity")),
            };
            if system_loginwindow
                && cwd_path.is_some_and(|path| {
                    !path.starts_with(&provenance.owner) && !provenance.references(path)
                })
            {
                observation.system_argv_unavailable += 1;
                complete = true;
                break;
            }
            let argv = argv.map_err(|_| pid_unavailable(hint.pid, "byte_argument_tokens"))?;
            if argv.is_empty() {
                return Err(pid_unavailable(hint.pid, "incomplete_snapshot"));
            }
            evaluate(provenance, cwd_path, &argv, &mut observation, started).map_err(
                |mut failure| {
                    failure.message = format!("pid={} {}", hint.pid, failure.message);
                    failure
                },
            )?;
            if cwd_path.is_none() {
                observation.unlinked_unrelated_cwd += 1;
            }
            observation.inspected_current_user += 1;
            complete = true;
            break;
        }
        if !complete || started.elapsed() > INSPECTION_TIME {
            return Err(unavailable("native process snapshot incomplete"));
        }
    }
    Ok(observation)
}

fn unrelated_unlinked_cwd(
    provenance: &Provenance,
    path: &Path,
    dev: u64,
    ino: u64,
    started: Instant,
) -> bool {
    if !path.is_absolute()
        || dev == 0
        || ino == 0
        || path.starts_with(&provenance.owner)
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return false;
    }
    // Check every anchor from the selected subtree up to its owner, even
    // when the kernel's former spelling is outside that tree.
    let mut anchors = HashSet::new();
    for anchor in provenance
        .root
        .ancestors()
        .take_while(|p| p.starts_with(&provenance.owner))
    {
        let Ok(metadata) = fs::metadata(anchor) else {
            return false;
        };
        if !metadata.is_dir() {
            return false;
        }
        anchors.insert((metadata_device(&metadata), metadata.ino()));
    }
    if anchors.contains(&(dev, ino)) {
        return false;
    }
    // A still-existing symlink/case-folded prefix can resolve under the owner
    // even though the full kernel path now returns ENOENT. Inspect identities
    // as well as spellings in case canonicalization preserves a filesystem alias.
    let Ok((resolved, false)) = resolve_operand(path, started, provenance) else {
        return false;
    };
    if resolved.starts_with(&provenance.owner) {
        return false;
    }
    resolved.ancestors().all(|ancestor| {
        if started.elapsed() > INSPECTION_TIME {
            return false;
        }
        match fs::metadata(ancestor) {
            Ok(m) => !anchors.contains(&(metadata_device(&m), m.ino())),
            Err(e) => e.raw_os_error() == Some(libc::ENOENT),
        }
    })
}

fn evaluate(
    provenance: &Provenance,
    cwd: Option<&Path>,
    argv: &[OsString],
    observation: &mut Observation,
    started: Instant,
) -> Result<(), GuardFailure> {
    let cwd = cwd
        .map(fs::canonicalize)
        .transpose()
        .map_err(|_| unavailable("working directory identity cannot be resolved"))?;
    if cwd
        .as_deref()
        .is_some_and(|path| provenance.references(path))
    {
        return Err(active("working directory is inside cache"));
    }
    let project_cwd = cwd
        .as_deref()
        .is_some_and(|path| path.starts_with(&provenance.owner));
    let program = Path::new(&argv[0])
        .file_name()
        .unwrap_or_default()
        .as_bytes();
    // An identified Go build tool can use any standalone cache, including the
    // runtime default or GOENV configuration. Missing argv GOCACHE is not
    // evidence that it uses a different cache.
    if (!provenance.cargo
        && matches!(
            program,
            b"go" | b"compile" | b"link" | b"cgo" | b"asm" | b"vet"
        ))
        || (project_cwd
            && ((provenance.cargo && matches!(program, b"cargo" | b"rustc" | b"rustdoc"))
                || (!provenance.cargo && program == b"go")))
    {
        return Err(active("compiler/build process may use the selected cache"));
    }
    if cwd.is_none() && provenance.cargo && matches!(program, b"cargo" | b"rustc" | b"rustdoc") {
        return Err(unavailable(
            "compiler/build process with unlinked working directory",
        ));
    }
    let mut bytes = 0usize;
    if argv.len() > MAX_ARGS + 1 {
        return Err(unavailable("argv count limit"));
    }
    for (operand_index, arg) in argv.iter().enumerate() {
        if started.elapsed() > INSPECTION_TIME {
            return Err(unavailable("path operand inspection time limit"));
        }
        let raw = arg.as_bytes();
        bytes = bytes
            .checked_add(raw.len())
            .ok_or_else(|| unavailable("argv size overflow"))?;
        if bytes > MAX_ARG_BYTES || raw.contains(&0) {
            return Err(unavailable("invalid or oversized byte argv"));
        }
        if raw.is_empty() {
            continue;
        }
        if cwd.is_none()
            && (provenance.hint(raw)
                || raw
                    .split(|b| *b == b'/')
                    .any(|part| matches!(part, b".." | b"target" | b"go-build"))
                || raw
                    .split(|b| *b == b'=')
                    .skip(1)
                    .any(|suffix| suffix.split(|b| *b == b'/').any(|part| part == b".."))
                || contains(raw, b"target/")
                || contains(raw, b"go-build/"))
        {
            return Err(unavailable(
                "relevant argument with unlinked working directory",
            ));
        }
        let operand = if raw.starts_with(b"--") {
            match raw.iter().position(|b| *b == b'=') {
                Some(equal) => &raw[equal + 1..],
                None => continue,
            }
        } else if raw.starts_with(b"-") {
            if (project_cwd && provenance.relative_cache_hint(raw)) || provenance.hint(raw) {
                return Err(unavailable(
                    "opaque relevant option requires interpretation",
                ));
            }
            continue;
        } else {
            raw
        };
        if operand.is_empty() {
            continue;
        }
        let path = Path::new(OsStr::from_bytes(operand));
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(cwd) = &cwd {
            cwd.join(path)
        } else {
            // No invented base for relative non-path tokens (URLs, opaque
            // unrelated flags). Absolute operands still get physical checks.
            continue;
        };
        let (resolved, impossible_path) = match resolve_operand(&joined, started, provenance) {
            Ok(resolved) => resolved,
            Err(error) if exclude_non_path_token(provenance, project_cwd, raw, &error) => {
                observation.non_path_tokens_excluded += 1;
                continue;
            }
            Err(error) => {
                return Err(unavailable(&format!(
                    "operandIndex={operand_index} operandBytes={} stage={} errno={}",
                    operand.len(),
                    error.stage,
                    error.errno.unwrap_or(0)
                )))
            }
        };
        if impossible_path {
            observation.non_path_tokens_excluded += 1;
        } else {
            observation.path_operands += 1;
        }
        if provenance.references(&resolved)
            || (cwd.is_none() && resolved.starts_with(&provenance.owner))
        {
            return Err(active("byte argv path operand resolves into cache"));
        }
        // Scripts/response/embedded option languages must not gain a clean
        // verdict by treating the entire expression as one nonexistent path.
        if !resolved.starts_with(&provenance.target)
            && (contains(operand, provenance.target.as_os_str().as_bytes())
                || (project_cwd && provenance.relative_cache_hint(operand)))
        {
            return Err(unavailable(
                "opaque relevant argument requires interpretation",
            ));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct OperandFailure {
    stage: &'static str,
    errno: Option<i32>,
    cache_prefix_seen: bool,
}
impl OperandFailure {
    fn io(stage: &'static str, error: std::io::Error, cache_prefix_seen: bool) -> Self {
        Self {
            stage,
            errno: error.raw_os_error(),
            cache_prefix_seen,
        }
    }
    fn stage(stage: &'static str, cache_prefix_seen: bool) -> Self {
        Self {
            stage,
            errno: None,
            cache_prefix_seen,
        }
    }
}
/// Only two OS errors prove the exact ordinary pathname cannot currently
/// resolve. Opaque interpretation is outside this narrow observation only when
/// neither provenance nor any physical cache prefix makes the token relevant.
fn exclude_non_path_token(
    provenance: &Provenance,
    project_cwd: bool,
    raw: &[u8],
    error: &OperandFailure,
) -> bool {
    matches!(error.errno, Some(libc::ENOTDIR | libc::ENAMETOOLONG))
        && !project_cwd
        && !error.cache_prefix_seen
        && !provenance.hint(raw)
        && !contains(raw, provenance.target.as_os_str().as_bytes())
        && !provenance.relative_cache_hint(raw)
}
/// Resolve existing prefixes before consuming `..`: lexical normalization alone
/// is wrong for a symlink prefix. Missing tails are retained as possible outputs.
fn resolve_operand(
    path: &Path,
    started: Instant,
    provenance: &Provenance,
) -> Result<(PathBuf, bool), OperandFailure> {
    // Native macOS filesystems reject ill-formed UTF-8 components (EILSEQ).
    // Keep these raw bytes for inspection, but never infer a clean path from a
    // failed or lossy conversion. Other platforms may support byte filenames.
    #[cfg(target_os = "macos")]
    if std::str::from_utf8(path.as_os_str().as_bytes()).is_err() {
        return Err(OperandFailure {
            stage: "invalid_utf8",
            errno: Some(libc::EILSEQ),
            cache_prefix_seen: false,
        });
    }
    let mut resolved = PathBuf::new();
    let mut cache_prefix_seen = false;
    let mut impossible_path = false;
    for component in path.components() {
        if started.elapsed() > INSPECTION_TIME {
            return Err(OperandFailure::stage(
                "operand_time_limit",
                cache_prefix_seen,
            ));
        }
        match component {
            Component::RootDir => resolved.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                cache_prefix_seen |= provenance.references(&resolved);
                match fs::symlink_metadata(&resolved) {
                    Ok(_) => {
                        resolved = fs::canonicalize(&resolved).map_err(|error| {
                            OperandFailure::io(
                                "operand_prefix_canonicalize",
                                error,
                                cache_prefix_seen,
                            )
                        })?;
                        cache_prefix_seen |= provenance.references(&resolved);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error)
                        if !cache_prefix_seen
                            && matches!(
                                error.raw_os_error(),
                                Some(libc::ENAMETOOLONG | libc::ENOTDIR)
                            ) =>
                    {
                        // No suffix can make this component traversable. Keep the
                        // prefix for the caller's opaque argument checks.
                        impossible_path = true;
                        break;
                    }
                    Err(error) => {
                        return Err(OperandFailure::io(
                            "operand_component_metadata",
                            error,
                            cache_prefix_seen,
                        ))
                    }
                }
            }
            Component::Prefix(_) => {
                return Err(OperandFailure::stage(
                    "unsupported_operand_prefix",
                    cache_prefix_seen,
                ))
            }
        }
    }
    Ok((resolved, impossible_path))
}

/// KERN_PROCARGS2 carries argc, executable path, NUL padding, argv and possibly
/// environment. Its public format has no explicit argv-start offset: leading
/// empty argv strings are indistinguishable from the padding. Skipping padding
/// then reading argc strings therefore returns a conservative superset of all
/// genuine nonempty arguments (possibly adding environment tokens). Prepend the
/// separate kernel executable for build-tool classification, and inspect EVERY
/// token, including the apparent argv[0]. No raw tokens reach observations.
fn parse_procargs(bytes: &[u8]) -> Result<Vec<OsString>, InspectError> {
    if bytes.len() < std::mem::size_of::<i32>() || bytes.len() > MAX_ARG_BYTES {
        return Err(InspectError::Unavailable);
    }
    let argc = i32::from_ne_bytes(
        bytes[..4]
            .try_into()
            .map_err(|_| InspectError::Unavailable)?,
    );
    if argc <= 0 || argc as usize > MAX_ARGS {
        return Err(InspectError::Unavailable);
    }
    let mut cursor = 4usize;
    let executable_end = bytes[cursor..]
        .iter()
        .position(|b| *b == 0)
        .ok_or(InspectError::Unavailable)?
        + cursor;
    if executable_end == cursor {
        return Err(InspectError::Unavailable);
    }
    let executable = OsString::from_vec(bytes[cursor..executable_end].to_vec());
    cursor = executable_end + 1;
    while bytes.get(cursor) == Some(&0) {
        cursor += 1;
    }
    let mut args = Vec::with_capacity(argc as usize + 1);
    args.push(executable);
    for _ in 0..argc {
        let remaining = bytes.get(cursor..).ok_or(InspectError::Unavailable)?;
        let end = remaining
            .iter()
            .position(|b| *b == 0)
            .ok_or(InspectError::Unavailable)?;
        args.push(OsString::from_vec(remaining[..end].to_vec()));
        cursor = cursor
            .checked_add(end + 1)
            .ok_or(InspectError::Unavailable)?;
    }
    Ok(args)
}

#[cfg(target_os = "macos")]
fn missing_vnode(vnode: &libc::vnode_info) -> bool {
    unsafe extern "C" {
        fn fsgetpath(
            path: *mut libc::c_char,
            size: usize,
            fsid: *const libc::fsid_t,
            inode: u64,
        ) -> libc::ssize_t;
    }
    // Darwin can return a stale spelling *and* stale nonzero link count from
    // PROC_PIDVNODEPATHINFO. Look up the same filesystem ID and inode
    // independently. ENOENT after a rename alone is not enough.
    let mut path = [0u8; libc::MAXPATHLEN as usize];
    let rc = unsafe {
        fsgetpath(
            path.as_mut_ptr().cast(),
            path.len(),
            &vnode.vi_fsid,
            vnode.vi_stat.vst_ino,
        )
    };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT)
}

/// Retrieve argv with its actual token boundaries for interpreter-hosted tools.
#[cfg(target_os = "macos")]
pub(super) fn interpreter_argv(pid: i32) -> Result<Vec<OsString>, String> {
    let mut native = Native::new().map_err(|e| e.message)?;
    match native.argv(pid) {
        // parse_procargs prepends the kernel executable before argv[0].
        Ok(tokens) => Ok(tokens.into_iter().skip(1).collect()),
        Err(InspectError::Gone) => Ok(Vec::new()),
        Err(_) => Err(format!(
            "Interpreter argument inspection unavailable for pid={pid}"
        )),
    }
}

#[cfg(target_os = "macos")]
struct Native {
    argmax: usize,
}
#[cfg(target_os = "macos")]
impl Native {
    fn new() -> Result<Self, GuardFailure> {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut argmax: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&argmax);
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut argmax as *mut libc::c_int).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0
            || size != std::mem::size_of_val(&argmax)
            || !(256..=MAX_ARG_BYTES).contains(&(argmax as usize))
        {
            return Err(unavailable("bounded KERN_ARGMAX unavailable"));
        }
        Ok(Self {
            argmax: argmax as usize,
        })
    }
    fn failure(pid: i32) -> InspectError {
        // The inspection errno alone does not prove disappearance. In
        // particular, kill(pid, 0) still succeeds for an unreaped zombie.
        let error = std::io::Error::last_os_error();
        let rc = unsafe { libc::kill(pid, 0) };
        if rc < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return InspectError::Gone;
        }
        if Self::kernel_pid_gone(pid) {
            return InspectError::Gone;
        }
        if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) {
            InspectError::PermissionDenied
        } else {
            InspectError::Unavailable
        }
    }

    fn kernel_pid_gone(pid: libc::pid_t) -> bool {
        unsafe extern "C" {
            fn cublet_darwin_pid_gone(pid: libc::pid_t) -> libc::c_int;
        }
        // A failed/partial query or a live reused PID is not evidence that
        // the PID is gone. Preserve the original inspection error in those cases.
        unsafe { cublet_darwin_pid_gone(pid) == 1 }
    }
}
#[cfg(target_os = "macos")]
impl Inspector for Native {
    fn birth(&mut self, pid: i32) -> Result<Birth, InspectError> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info);
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size as i32,
            )
        };
        if got != size as i32 || info.pbi_pid != pid as u32 {
            return Err(Self::failure(pid));
        }
        Ok(Birth {
            sec: info.pbi_start_tvsec,
            usec: info.pbi_start_tvusec,
            uids: [info.pbi_uid, info.pbi_ruid, info.pbi_svuid],
        })
    }
    fn cwd(&mut self, pid: i32) -> Result<WorkingDirectory, InspectError> {
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info);
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                size as i32,
            )
        };
        if got != size as i32 {
            return Err(Self::failure(pid));
        }
        let bytes: Vec<u8> = info
            .pvi_cdir
            .vip_path
            .iter()
            .flatten()
            .map(|b| *b as u8)
            .collect();
        let end = bytes
            .iter()
            .position(|b| *b == 0)
            .ok_or(InspectError::Unavailable)?;
        let path = PathBuf::from(OsString::from_vec(bytes[..end].to_vec()));
        if !path.is_absolute() {
            return Err(InspectError::Unavailable);
        }
        bind_working_directory(
            &path,
            info.pvi_cdir.vip_vi.vi_stat.vst_dev as u64,
            info.pvi_cdir.vip_vi.vi_stat.vst_ino,
            || missing_vnode(&info.pvi_cdir.vip_vi),
        )
    }
    fn executable_path(&mut self, pid: i32) -> Result<OsString, InspectError> {
        // proc_pidpath reads the kernel's executable vnode, not mutable argv.
        let mut bytes = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let got = unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), bytes.len() as u32) };
        if got <= 0 {
            return Err(
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
                    InspectError::PermissionDenied
                } else {
                    InspectError::Unavailable
                },
            );
        }
        bytes
            .iter()
            .position(|b| *b == 0)
            .filter(|end| *end == got as usize)
            .map(|end| OsString::from_vec(bytes[..end].to_vec()))
            .ok_or(InspectError::Unavailable)
    }
    fn is_system_loginwindow(&mut self, pid: i32) -> bool {
        self.executable_path(pid).is_ok_and(|path| {
            path.as_bytes()
                == b"/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow"
        })
    }
    fn has_platform_identity(&mut self, pid: i32, signed_id: &[u8]) -> bool {
        // XNU's read-only code-signing operations. CS_OPS_IDENTITY returns
        // an 8-byte blob header (big-endian total length) then a NUL-terminated ID.
        unsafe extern "C" {
            fn csops(
                pid: libc::pid_t,
                op: libc::c_uint,
                data: *mut libc::c_void,
                len: usize,
            ) -> libc::c_int;
        }
        const CS_OPS_STATUS: libc::c_uint = 0;
        const CS_OPS_IDENTITY: libc::c_uint = 11;
        const VALID_PLATFORM: u32 = 0x0400_0001; // CS_PLATFORM_BINARY | CS_VALID
        let mut flags = 0u32;
        let rc = unsafe {
            csops(
                pid,
                CS_OPS_STATUS,
                (&mut flags as *mut u32).cast(),
                std::mem::size_of::<u32>(),
            )
        };
        if rc != 0 || flags & VALID_PLATFORM != VALID_PLATFORM {
            return false;
        }
        let mut blob = [0u8; 64];
        let rc = unsafe { csops(pid, CS_OPS_IDENTITY, blob.as_mut_ptr().cast(), blob.len()) };
        let end = u32::from_be_bytes([blob[4], blob[5], blob[6], blob[7]]) as usize;
        rc == 0 && blob.get(8..end) == Some(signed_id)
    }
    fn argv(&mut self, pid: i32) -> Result<Vec<OsString>, InspectError> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut bytes = vec![0u8; self.argmax];
        let mut size = bytes.len();
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                bytes.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size > bytes.len() {
            return Err(Self::failure(pid));
        }
        bytes.truncate(size);
        parse_procargs(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "cublet-process-refs-{}-{}",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::write(
                path.join("Cargo.toml"),
                b"[package]\nname=\"owned-fixture\"\nversion=\"0.0.0\"\n",
            )
            .unwrap();
            fs::create_dir_all(path.join("target/debug/deps")).unwrap();
            fs::write(path.join("target/debug/deps/input.o"), b"owned fixture").unwrap();
            Self(fs::canonicalize(path).unwrap())
        }
        fn provenance(&self) -> Provenance {
            Provenance::load("rust_target", &self.0.join("target")).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn os(bytes: &[u8]) -> OsString {
        OsString::from_vec(bytes.to_vec())
    }
    fn disposition(result: Result<Observation, GuardFailure>) -> GuardDisposition {
        result.unwrap_err().disposition
    }
    fn run(f: &Fixture, cwd: &Path, args: &[&[u8]]) -> Result<Observation, GuardFailure> {
        let mut observation = Observation::default();
        evaluate(
            &f.provenance(),
            Some(cwd),
            &args.iter().map(|a| os(a)).collect::<Vec<_>>(),
            &mut observation,
            Instant::now(),
        )?;
        Ok(observation)
    }
    fn procargs(args: &[&[u8]]) -> Vec<u8> {
        let mut bytes = (args.len() as i32).to_ne_bytes().to_vec();
        bytes.extend_from_slice(b"/bin/python3\0\0\0");
        for arg in args {
            bytes.extend_from_slice(arg);
            bytes.push(0);
        }
        bytes.extend_from_slice(b"ENV=must-not-become-argv\0");
        bytes
    }

    #[test]
    fn parser_preserves_interior_empty_non_utf8_space_and_bounded_token_count() {
        let args: &[&[u8]] = &[
            b"python3",
            b"",
            b"target/debug/deps/space \xff.o",
            b"--input=target/debug/deps/input.o",
        ];
        assert_eq!(
            parse_procargs(&procargs(args)).unwrap(),
            std::iter::once(os(b"/bin/python3"))
                .chain(args.iter().map(|a| os(a)))
                .collect::<Vec<_>>()
        );
        assert!(parse_procargs(&0_i32.to_ne_bytes()).is_err());
        assert!(parse_procargs(&(-1_i32).to_ne_bytes()).is_err());
        assert!(parse_procargs(&[1, 0]).is_err());
        let mut truncated = 2_i32.to_ne_bytes().to_vec();
        truncated.extend_from_slice(b"/bin/tool\0tool\0unterminated");
        assert!(parse_procargs(&truncated).is_err());
        let mut no_executable = 1_i32.to_ne_bytes().to_vec();
        no_executable.extend_from_slice(b"\0tool\0");
        assert!(parse_procargs(&no_executable).is_err());
    }

    #[test]
    fn leading_empty_argv_keeps_first_apparent_path_and_kernel_builder_identity() {
        let f = Fixture::new();
        let tokens = parse_procargs(&procargs(&[b"", b"target/debug/deps/input.o"])).unwrap();
        assert_eq!(tokens[0], os(b"/bin/python3"));
        assert_eq!(tokens[1], os(b"target/debug/deps/input.o"));
        assert_eq!(tokens[2], os(b"ENV=must-not-become-argv"));
        let mut observation = Observation::default();
        assert_eq!(
            evaluate(
                &f.provenance(),
                Some(&f.0),
                &tokens,
                &mut observation,
                Instant::now()
            )
            .unwrap_err()
            .disposition,
            GuardDisposition::ObservedActive
        );
        let mut builder = 2_i32.to_ne_bytes().to_vec();
        builder.extend_from_slice(b"/usr/bin/cargo\0\0\0\0build\0ENV=value\0");
        let tokens = parse_procargs(&builder).unwrap();
        assert_eq!(tokens[0], os(b"/usr/bin/cargo"));
        assert_eq!(
            evaluate(
                &f.provenance(),
                Some(&f.0),
                &tokens,
                &mut observation,
                Instant::now()
            )
            .unwrap_err()
            .disposition,
            GuardDisposition::ObservedActive
        );
        let mut missing = 1_i32.to_ne_bytes().to_vec();
        missing.extend_from_slice(b"/bin/tool\0\0\0");
        assert!(parse_procargs(&missing).is_err());
    }

    #[test]
    fn unopened_relative_argument_and_option_retain_but_repo_residency_does_not() {
        let f = Fixture::new();
        assert_eq!(
            disposition(run(&f, &f.0, &[b"python3", b"target/debug/deps/input.o"])),
            GuardDisposition::ObservedActive
        );
        assert_eq!(
            disposition(run(
                &f,
                &f.0,
                &[b"python3", b"--input=target/debug/deps/input.o"]
            )),
            GuardDisposition::ObservedActive
        );
        assert!(run(
            &f,
            &f.0,
            &[
                b"python3",
                b"-c",
                b"import time; time.sleep(5)",
                b"unrelated.txt"
            ]
        )
        .is_ok());
        fs::write(f.0.join("source.rs"), b"source").unwrap();
        let source = f.0.join("source.rs");
        assert!(run(&f, &f.0, &[b"python3", source.as_os_str().as_bytes()]).is_ok());
        assert_eq!(
            disposition(run(&f, &f.0.join("target/debug"), &[b"python3"])),
            GuardDisposition::ObservedActive
        );
        assert_eq!(
            disposition(run(&f, &f.0, &[b"cargo", b"build"])),
            GuardDisposition::ObservedActive
        );
    }

    #[test]
    fn paths_preserve_spaces_non_utf8_parent_and_symlink_prefix_identity() {
        let f = Fixture::new();
        let spaced = f.0.join("target/debug/deps/space input.o");
        fs::write(&spaced, b"owned bytes").unwrap();
        assert_eq!(
            disposition(run(
                &f,
                &f.0,
                &[b"consumer", b"target/debug/deps/space input.o"]
            )),
            GuardDisposition::ObservedActive
        );
        let path = f.0.join("target/debug/deps").join(os(b"space \xff.o"));
        #[cfg(target_os = "macos")]
        {
            let write = fs::write(&path, b"owned bytes");
            assert!(
                write.is_err(),
                "native macOS fixture must reject invalid UTF-8 filename"
            );
            assert_eq!(
                disposition(run(
                    &f,
                    &f.0,
                    &[b"consumer", b"target/debug/deps/space \xff.o"]
                )),
                GuardDisposition::InspectionUnavailable
            );
            assert_eq!(
                disposition(run(&f, &f.0, &[b"consumer", path.as_os_str().as_bytes()])),
                GuardDisposition::InspectionUnavailable
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            fs::write(&path, b"owned bytes").unwrap();
            assert_eq!(
                disposition(run(
                    &f,
                    &f.0,
                    &[b"consumer", b"target/debug/deps/space \xff.o"]
                )),
                GuardDisposition::ObservedActive
            );
            assert_eq!(
                disposition(run(&f, &f.0, &[b"consumer", path.as_os_str().as_bytes()])),
                GuardDisposition::ObservedActive
            );
        }
        symlink(f.0.join("target/debug/deps"), f.0.join("alias")).unwrap();
        assert_eq!(
            disposition(run(&f, &f.0, &[b"consumer", b"alias/../deps/input.o"])),
            GuardDisposition::ObservedActive
        );
        let outside = f.0.join("outside");
        fs::create_dir(&outside).unwrap();
        assert_eq!(
            disposition(run(
                &f,
                &outside,
                &[b"consumer", b"../target/debug/deps/input.o"]
            )),
            GuardDisposition::ObservedActive
        );
        assert_eq!(
            disposition(run(&f, &f.0, &[b"consumer", b"target/debug/deps/future.o"])),
            GuardDisposition::ObservedActive
        );
    }

    #[test]
    fn opaque_relevant_forms_retain_as_unknown_without_lossy_decode() {
        let f = Fixture::new();
        assert_eq!(
            disposition(run(
                &f,
                &f.0,
                &[b"consumer", b"-Ldependency=target/debug/deps"]
            )),
            GuardDisposition::InspectionUnavailable
        );
        assert_eq!(
            disposition(run(
                &f,
                &f.0,
                &[b"python3", b"-c", b"open('target/debug/deps/input.o\xff')"]
            )),
            GuardDisposition::InspectionUnavailable
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            disposition(run(&f, &f.0, &[b"consumer", b"unrelated \xff"])),
            GuardDisposition::InspectionUnavailable
        );
        #[cfg(not(target_os = "macos"))]
        assert!(run(&f, &f.0, &[b"consumer", b"unrelated \xff"]).is_ok());
    }

    #[test]
    fn impossible_components_stop_only_before_physical_cache_prefix() {
        let f = Fixture::new();
        let outside = Fixture::new();
        let long = format!("{}/suffix", "x".repeat(943));
        for cwd in [&outside.0, &f.0] {
            let observed = run(&f, cwd, &[b"consumer", long.as_bytes()]).unwrap();
            assert_eq!(observed.non_path_tokens_excluded, 1);
            fs::write(cwd.join("ordinary-file"), b"ordinary file").unwrap();
            let observed = run(&f, cwd, &[b"consumer", b"ordinary-file/suffix"]).unwrap();
            assert_eq!(observed.non_path_tokens_excluded, 1);
        }
        let selected_long = format!("target/{long}");
        assert_eq!(
            disposition(run(&f, &f.0, &[b"consumer", selected_long.as_bytes()])),
            GuardDisposition::InspectionUnavailable
        );
        let selected_hint = f.0.join("target/debug/deps/input.o/suffix");
        assert_eq!(
            disposition(run(
                &f,
                &outside.0,
                &[b"consumer", selected_hint.as_os_str().as_bytes()]
            )),
            GuardDisposition::InspectionUnavailable
        );
        symlink(f.0.join("target"), outside.0.join("alias")).unwrap();
        // No raw target/owner/cache text: the successfully resolved symlink
        // prefix is what makes this otherwise ENOTDIR token relevant.
        assert_eq!(
            disposition(run(
                &f,
                &outside.0,
                &[b"consumer", b"alias/debug/deps/input.o/suffix"]
            )),
            GuardDisposition::InspectionUnavailable
        );
    }

    #[test]
    fn non_path_rule_never_excludes_permission_io_encoding_loop_or_budget_errors() {
        let f = Fixture::new();
        let provenance = f.provenance();
        for errno in [
            libc::EACCES,
            libc::EPERM,
            libc::EIO,
            libc::ELOOP,
            libc::EILSEQ,
        ] {
            let error = OperandFailure::io(
                "injected_metadata",
                std::io::Error::from_raw_os_error(errno),
                false,
            );
            assert!(!exclude_non_path_token(
                &provenance,
                false,
                b"opaque",
                &error
            ));
        }
        assert!(!exclude_non_path_token(
            &provenance,
            false,
            b"opaque",
            &OperandFailure::stage("operand_time_limit", false)
        ));
        for errno in [libc::ENOTDIR, libc::ENAMETOOLONG] {
            let error = OperandFailure::io(
                "injected_metadata",
                std::io::Error::from_raw_os_error(errno),
                false,
            );
            assert!(exclude_non_path_token(
                &provenance,
                false,
                b"opaque",
                &error
            ));
            assert!(!exclude_non_path_token(
                &provenance,
                true,
                b"opaque",
                &error
            ));
            assert!(!exclude_non_path_token(
                &provenance,
                false,
                b"target/opaque",
                &error
            ));
            assert!(!exclude_non_path_token(
                &provenance,
                false,
                b"opaque",
                &OperandFailure {
                    cache_prefix_seen: true,
                    ..error
                }
            ));
        }
    }

    fn birth(sec: u64) -> Birth {
        Birth {
            sec,
            usec: 0,
            uids: [unsafe { libc::getuid() }; 3],
        }
    }
    struct Fake {
        births: VecDeque<Result<Birth, InspectError>>,
        cwd: Result<WorkingDirectory, InspectError>,
        cwd_changes: VecDeque<Result<WorkingDirectory, InspectError>>,
        argv: Result<Vec<OsString>, InspectError>,
        executable_path: Result<OsString, InspectError>,
        platform_identity: Option<&'static [u8]>,
        system_loginwindow: bool,
    }
    impl Inspector for Fake {
        fn birth(&mut self, _: i32) -> Result<Birth, InspectError> {
            self.births.pop_front().expect("unexpected birth read")
        }
        fn cwd(&mut self, _: i32) -> Result<WorkingDirectory, InspectError> {
            self.cwd_changes
                .pop_front()
                .unwrap_or_else(|| self.cwd.clone())
        }
        fn argv(&mut self, _: i32) -> Result<Vec<OsString>, InspectError> {
            self.argv.clone()
        }
        fn executable_path(&mut self, _: i32) -> Result<OsString, InspectError> {
            self.executable_path.clone()
        }
        fn has_platform_identity(&mut self, _: i32, signed_id: &[u8]) -> bool {
            self.platform_identity == Some(signed_id)
        }
        fn is_system_loginwindow(&mut self, _: i32) -> bool {
            self.system_loginwindow
        }
    }
    fn working_directory(path: &Path) -> WorkingDirectory {
        let metadata = fs::metadata(path).unwrap();
        bind_working_directory(path, metadata_device(&metadata), metadata.ino(), || false).unwrap()
    }
    fn fake(f: &Fixture, births: &[Result<Birth, InspectError>]) -> Fake {
        Fake {
            births: births.iter().cloned().collect(),
            cwd: Ok(working_directory(&f.0)),
            cwd_changes: VecDeque::new(),
            argv: Ok(vec![os(b"resident"), os(b"unrelated")]),
            executable_path: Err(InspectError::Unavailable),
            platform_identity: None,
            system_loginwindow: false,
        }
    }
    fn ps() -> Vec<u8> {
        let uid = unsafe { libc::getuid() };
        format!("2000000000 {uid} {uid} {uid} resident\n").into_bytes()
    }
    fn foreign_uid() -> u32 {
        let uid = unsafe { libc::getuid() };
        let euid = unsafe { libc::geteuid() };
        (0..=2)
            .find(|candidate| *candidate != uid && *candidate != euid)
            .unwrap()
    }
    fn foreign_ps(command: &str) -> Vec<u8> {
        let uid = foreign_uid();
        format!("2000000000 {uid} {uid} {uid} {command}\n").into_bytes()
    }

    #[test]
    fn cwd_path_must_match_native_vnode_identity_not_only_absolute_tail() {
        let f = Fixture::new();
        let original = working_directory(&f.0);
        let tail = f.0.join("unrelated-tail");
        fs::create_dir(&tail).unwrap();
        assert!(bind_working_directory(&tail, original.dev, original.ino, || false).is_err());
        assert!(bind_working_directory(
            &f.0.join("missing-tail"),
            original.dev,
            original.ino,
            || false
        )
        .is_err());
        assert!(bind_working_directory(
            Path::new("relative-tail"),
            original.dev,
            original.ino,
            || false
        )
        .is_err());
        assert!(
            bind_working_directory(&f.0, original.dev.wrapping_add(1), original.ino, || false)
                .is_err()
        );
        assert!(bind_working_directory(&f.0, original.dev, 0, || false).is_err());
        assert_eq!(
            bind_working_directory(&f.0, original.dev, original.ino, || false).unwrap(),
            original
        );
    }

    #[test]
    fn same_pid_cwd_churn_retries_once_and_repeated_change_is_unknown() {
        let f = Fixture::new();
        let second = f.0.join("second");
        fs::create_dir(&second).unwrap();
        let first = working_directory(&f.0);
        let second = working_directory(&second);
        let births = vec![Ok(birth(1)); 4];
        let mut once = fake(&f, &births);
        once.cwd_changes = [
            Ok(first.clone()),
            Ok(second.clone()),
            Ok(second.clone()),
            Ok(second.clone()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            inspect(&f.provenance(), &ps(), &mut once)
                .unwrap()
                .retried_pids,
            1
        );
        let mut twice = fake(&f, &births);
        twice.cwd_changes = [Ok(first.clone()), Ok(second.clone()), Ok(second), Ok(first)]
            .into_iter()
            .collect();
        assert_eq!(
            disposition(inspect(&f.provenance(), &ps(), &mut twice)),
            GuardDisposition::InspectionUnavailable
        );
    }

    #[test]
    fn pid_reuse_retries_one_snapshot_and_repeated_churn_retains() {
        let f = Fixture::new();
        let mut once = fake(
            &f,
            &[Ok(birth(1)), Ok(birth(2)), Ok(birth(2)), Ok(birth(2))],
        );
        let observed = inspect(&f.provenance(), &ps(), &mut once).unwrap();
        assert_eq!(observed.retried_pids, 1);
        assert_eq!(observed.inspected_current_user, 1);
        let mut twice = fake(
            &f,
            &[Ok(birth(1)), Ok(birth(2)), Ok(birth(2)), Ok(birth(3))],
        );
        assert_eq!(
            disposition(inspect(&f.provenance(), &ps(), &mut twice)),
            GuardDisposition::InspectionUnavailable
        );
    }

    #[test]
    fn relevant_permission_missing_cwd_and_unknown_birth_retain() {
        let f = Fixture::new();
        let mut denied = fake(&f, &[Ok(birth(1)), Ok(birth(1))]);
        denied.argv = Err(InspectError::Unavailable);
        assert_eq!(
            disposition(inspect(&f.provenance(), &ps(), &mut denied)),
            GuardDisposition::InspectionUnavailable
        );
        let mut no_cwd = fake(&f, &[Ok(birth(1)), Ok(birth(1))]);
        no_cwd.cwd = Err(InspectError::Unavailable);
        assert_eq!(
            disposition(inspect(&f.provenance(), &ps(), &mut no_cwd)),
            GuardDisposition::InspectionUnavailable
        );
        let mut unknown = fake(&f, &[Err(InspectError::Unavailable)]);
        assert_eq!(
            disposition(inspect(&f.provenance(), &ps(), &mut unknown)),
            GuardDisposition::InspectionUnavailable
        );
    }

    #[test]
    fn verified_disappearance_and_foreign_uid_boundary_are_counted() {
        let f = Fixture::new();
        let mut gone = fake(&f, &[Ok(birth(1)), Err(InspectError::Gone)]);
        gone.argv = Err(InspectError::Unavailable);
        assert_eq!(
            inspect(&f.provenance(), &ps(), &mut gone)
                .unwrap()
                .disappeared_pids,
            1
        );
        let mut other = fake(
            &f,
            &[Ok(Birth {
                uids: [foreign_uid(); 3],
                ..birth(1)
            })],
        );
        let observed = inspect(&f.provenance(), &foreign_ps("resident"), &mut other).unwrap();
        assert_eq!(observed.outside_user_provenance, 1);
        assert_eq!(observed.inspected_current_user, 0);
        assert!(observed.coverage_boundary.contains("foreign"));
        let mut other_hint = fake(
            &f,
            &[Ok(Birth {
                uids: [foreign_uid(); 3],
                ..birth(1)
            })],
        );
        let hint = foreign_ps(&format!("consumer {}", f.0.display()));
        assert_eq!(
            disposition(inspect(&f.provenance(), &hint, &mut other_hint)),
            GuardDisposition::InspectionUnavailable
        );
    }

    #[test]
    fn structured_effective_uid_boundary_requires_no_hint() {
        let f = Fixture::new();
        let uid = unsafe { libc::getuid() };
        let foreign = foreign_uid();
        for current_slot in 0..3 {
            let mut uids = [foreign; 3];
            uids[current_slot] = uid;
            let ps = |command: &str| {
                format!("2000000000 {} {} {} {command}\n", uids[0], uids[1], uids[2])
            };
            let mut denied = fake(&f, &[Err(InspectError::PermissionDenied)]);
            let failure =
                inspect(&f.provenance(), ps("cargo build").as_bytes(), &mut denied).unwrap_err();
            assert!(failure.message.contains("ownership_birth"));
            if current_slot != 0 {
                let mut denied = fake(&f, &[]);
                let relevant = ps(&format!("resident {}", f.0.display()));
                let failure =
                    inspect(&f.provenance(), relevant.as_bytes(), &mut denied).unwrap_err();
                assert!(failure.message.contains("foreign_uid_owner_hint"));
            }
        }
        let mut ownership_changed = fake(
            &f,
            &[Ok(Birth {
                uids: [foreign_uid(); 3],
                ..birth(1)
            })],
        );
        let failure = inspect(&f.provenance(), &ps(), &mut ownership_changed).unwrap_err();
        assert_eq!(failure.disposition, GuardDisposition::InspectionUnavailable);
        assert!(failure.message.contains("ownership_changed_since_ps"));
        // No native call is available: a successfully parsed foreign snapshot,
        // rather than a permission error, is the sole boundary evidence.
        let mut foreign_only = fake(&f, &[]);
        let observed = inspect(
            &f.provenance(),
            &foreign_ps("foreign-resident"),
            &mut foreign_only,
        )
        .unwrap();
        assert_eq!(observed.outside_user_provenance, 1);
        assert_eq!(observed.inspected_current_user, 0);
        for malformed in [
            "2000000000 1 2 command",
            "2000000000 1 2 nope command",
            "2000000000 1 2 -3 command",
            "2000000000 1 2 4294967296 command",
            "2000000000 1 2 3",
            "2000000000 +1 2 3 command",
        ] {
            assert!(enumerate(malformed.as_bytes(), &f.provenance()).is_err());
        }
    }

    #[test]
    fn mixed_uid_root_exception_requires_exact_system_identity_and_no_hints() {
        let f = Fixture::new();
        let provenance = f.provenance();
        let uids = [0, 501, 0];
        let observe =
            |uids: [u32; 3], command: &str, executable_path, platform_identity, births: &[_]| {
                let ps = format!("2000000000 {} {} {} {command}\n", uids[0], uids[1], uids[2]);
                let mut inspector = fake(&f, births);
                inspector.executable_path = executable_path;
                inspector.platform_identity = platform_identity;
                inspect_for_user(&provenance, ps.as_bytes(), &mut inspector, 501, 501)
            };
        let denied = [Err(InspectError::PermissionDenied)];
        let arbitrary = observe(
            uids,
            "cargo build",
            Ok(os(b"/opt/bin/cargo")),
            None,
            &denied,
        )
        .unwrap_err();
        assert!(arbitrary.message.contains("ownership_birth"));

        for (path, command, hidden, signed_id) in [
            (
                SYSTEM_LOGIN,
                "login /usr/bin/login -pf user",
                "login (login)",
                b"com.apple.login\0".as_slice(),
            ),
            (
                SYSTEM_PS,
                "ps /bin/ps -ax",
                "ps (ps)",
                b"com.apple.ps\0".as_slice(),
            ),
        ] {
            let observed = observe(uids, command, Ok(os(path)), None, &[]).unwrap();
            assert_eq!(observed.outside_user_provenance, 1);
            assert_eq!(observed.inspected_current_user, 0);
            let observed = observe(
                uids,
                hidden,
                Err(InspectError::PermissionDenied),
                Some(signed_id),
                &[],
            )
            .unwrap();
            assert_eq!(observed.outside_user_provenance, 1);
            assert!(observe(
                uids,
                command,
                Err(InspectError::PermissionDenied),
                None,
                &denied
            )
            .is_err());
            assert!(observe(
                uids,
                command,
                Err(InspectError::Unavailable),
                Some(signed_id),
                &denied
            )
            .is_err());
            assert!(observe(
                [502, 501, 502],
                command,
                Ok(os(path)),
                Some(signed_id),
                &denied
            )
            .is_err());
            for hint in [
                format!("{command} {}", f.0.display()),
                format!("{command} target/debug/foo"),
            ] {
                let failure = observe(uids, &hint, Ok(os(path)), Some(signed_id), &[]).unwrap_err();
                assert!(failure.message.contains("foreign_uid_owner_hint"));
            }
        }

        for (command, executable_path, platform_identity) in [
            (
                "login /usr/bin/login -pf user",
                Ok(os(b"/opt/bin/login")),
                Some(b"com.apple.login\0".as_slice()),
            ),
            (
                "login /usr/bin/login-wrapper",
                Err(InspectError::PermissionDenied),
                Some(b"com.apple.login\0".as_slice()),
            ),
            (
                "cargo /usr/bin/login",
                Err(InspectError::PermissionDenied),
                Some(b"com.apple.login\0".as_slice()),
            ),
            (
                "login /usr/bin/login",
                Err(InspectError::PermissionDenied),
                Some(b"com.apple.ps\0".as_slice()),
            ),
        ] {
            assert!(observe(uids, command, executable_path, platform_identity, &denied).is_err());
        }
    }

    #[test]
    fn missing_cwd_exception_requires_repeated_vnode_identity_and_unrelated_arguments() {
        let f = Fixture::new();
        let cwd =
            f.0.parent()
                .unwrap()
                .join(f.0.file_name().unwrap())
                .with_extension("removed");
        fs::create_dir(&cwd).unwrap();
        let vnode = working_directory(&cwd);
        fs::remove_dir(&cwd).unwrap();
        assert_eq!(
            bind_working_directory(&cwd, vnode.dev, vnode.ino, || false),
            Err(InspectError::Unavailable)
        );
        let unlinked = bind_working_directory(&cwd, vnode.dev, vnode.ino, || true).unwrap_err();
        assert_eq!(
            unlinked,
            InspectError::UnlinkedCwd {
                path: cwd.clone(),
                dev: vnode.dev,
                ino: vnode.ino
            }
        );
        let provenance = f.provenance();
        let simulate = |cwd: InspectError, args: Vec<OsString>| {
            let mut inspector = fake(&f, &[Ok(birth(1)), Ok(birth(1))]);
            inspector.cwd = Err(cwd);
            inspector.argv = Ok(args);
            inspect(&provenance, &ps(), &mut inspector)
        };
        let clean = || {
            vec![
                os(b"/usr/bin/true"),
                os(b"chrome-extension://opaque/index.html"),
            ]
        };
        let observed = simulate(unlinked.clone(), clean()).unwrap();
        assert_eq!(observed.unlinked_unrelated_cwd, 1);
        assert_eq!(
            serde_json::to_value(observed).unwrap()["unlinkedUnrelatedCwd"],
            1
        );

        let alias = cwd.with_extension("alias");
        symlink(&f.0, &alias).unwrap();
        for path in [
            f.0.join("target/deleted"),
            f.0.join("deleted"),
            alias.join("deleted"),
            cwd.join("../").join(f.0.file_name().unwrap()),
        ] {
            assert!(simulate(
                InspectError::UnlinkedCwd {
                    path,
                    dev: vnode.dev,
                    ino: vnode.ino
                },
                clean()
            )
            .is_err());
        }
        fs::remove_file(&alias).unwrap();
        for anchor in [&provenance.root, &provenance.target, &provenance.owner] {
            let live = working_directory(anchor);
            assert!(simulate(
                InspectError::UnlinkedCwd {
                    path: cwd.clone(),
                    dev: live.dev,
                    ino: live.ino
                },
                clean()
            )
            .is_err());
        }
        for arg in [
            provenance.root.join("debug/operand").into_os_string(),
            os(b"target/debug/operand"),
            os(b"go-build/ab/operand"),
            os(b"../maybe/operand"),
            os(b"--output=../maybe/operand"),
        ] {
            assert!(simulate(unlinked.clone(), vec![os(b"consumer"), arg]).is_err());
        }
        assert!(simulate(InspectError::PermissionDenied, clean())
            .unwrap_err()
            .message
            .contains("cwd_identity"));
        let mut denied = fake(&f, &[Ok(birth(1)), Ok(birth(1))]);
        denied.cwd = Err(unlinked);
        denied.argv = Err(InspectError::PermissionDenied);
        assert!(inspect(&provenance, &ps(), &mut denied)
            .unwrap_err()
            .message
            .contains("byte_argument_tokens"));
    }

    #[test]
    fn mixed_root_loginwindow_argv_denial_is_a_narrow_kernel_identity_exception() {
        let f = Fixture::new();
        let uid = unsafe { libc::getuid() };
        if uid == 0 {
            return;
        }
        let system_birth = Birth {
            uids: [uid, 0, 0],
            ..birth(1)
        };
        let ps = format!("2000000000 {uid} 0 0 loginwindow console\n");
        let simulate = |kernel_match: bool, cwd: &Path, argv: InspectError| {
            let mut inspector = fake(&f, &[Ok(system_birth), Ok(system_birth)]);
            inspector.cwd = Ok(working_directory(cwd));
            inspector.argv = Err(argv);
            inspector.system_loginwindow = kernel_match;
            inspect(&f.provenance(), ps.as_bytes(), &mut inspector)
        };
        let outside = f.0.parent().unwrap();
        assert_eq!(
            simulate(true, outside, InspectError::PermissionDenied)
                .unwrap()
                .system_argv_unavailable,
            1
        );
        assert!(simulate(false, outside, InspectError::PermissionDenied).is_err());
        assert!(simulate(true, outside, InspectError::Unavailable).is_err());
        assert!(simulate(true, &f.0, InspectError::PermissionDenied).is_err());
    }

    #[test]
    fn standalone_go_cache_retains_default_and_custom_cache_builders() {
        let f = Fixture::new();
        let cache = f.0.join("Library/Caches/go-build");
        fs::create_dir_all(cache.join("ab")).unwrap();
        fs::write(cache.join("trim.txt"), b"0").unwrap();
        let provenance = Provenance::load("go_build_cache", &cache).unwrap();
        assert_eq!(provenance.owner, provenance.target);
        let mut observation = Observation::default();
        for program in ["go", "compile", "link", "cgo", "asm", "vet"] {
            for args in [
                vec![format!("/opt/go/bin/{program}").into(), "build".into()],
                vec![
                    format!("/opt/go/bin/{program}").into(),
                    format!("GOCACHE={}", cache.display()).into(),
                ],
            ] {
                let failure = evaluate(
                    &provenance,
                    Some(&f.0),
                    &args,
                    &mut observation,
                    Instant::now(),
                )
                .unwrap_err();
                assert_eq!(failure.disposition, GuardDisposition::ObservedActive);
            }
        }
        evaluate(
            &provenance,
            Some(&f.0),
            &[os(b"/usr/bin/true")],
            &mut observation,
            Instant::now(),
        )
        .unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_zombie_birth_is_gone_and_inspection_counts_disappearance() {
        use std::process::{Child, Command};

        struct ReapChild(Child);
        impl Drop for ReapChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let f = Fixture::new();
        let mut native = Native::new().unwrap();
        let mut child = ReapChild(Command::new("/usr/bin/true").spawn().unwrap());
        let pid = child.0.id() as libc::pid_t;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut status,
                    libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
                )
            };
            if rc == 0 && unsafe { status.si_pid() } == pid {
                break;
            }
            if rc < 0 {
                let error = std::io::Error::last_os_error();
                assert_eq!(error.raw_os_error(), Some(libc::EINTR), "{error}");
            }
            assert!(Instant::now() < deadline, "child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }

        // waitid with WNOWAIT observed exit without reaping the PID.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        assert!(!Native::kernel_pid_gone(std::process::id() as libc::pid_t));
        assert_eq!(native.birth(pid), Err(InspectError::Gone));
        let uid = unsafe { libc::getuid() };
        let euid = unsafe { libc::geteuid() };
        let ps = format!("{pid} {euid} {uid} {euid} /usr/bin/true\n");
        let observed = inspect(&f.provenance(), ps.as_bytes(), &mut native).unwrap();
        assert_eq!(observed.disappeared_pids, 1);
        assert_eq!(observed.inspected_current_user, 0);
        assert!(child.0.wait().unwrap().success());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_vnode_lookup_distinguishes_renamed_and_removed_cwd() {
        use std::process::{Command, Stdio};
        let f = Fixture::new();
        let project = f.0.join("project");
        let renamed = f.0.join("renamed");
        fs::create_dir(&project).unwrap();
        let native = &mut Native::new().unwrap();
        let mut child = Command::new("/bin/cat")
            .current_dir(&project)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let before = native.cwd(pid);
        let rename = fs::rename(&project, &renamed);
        let moved = native.cwd(pid);
        let remove = fs::remove_dir(&renamed);
        let unlinked = native.cwd(pid);
        let _ = child.kill();
        let _ = child.wait();
        rename.unwrap();
        remove.unwrap();
        let before = before.unwrap();
        assert_eq!(
            moved.unwrap(),
            WorkingDirectory {
                path: renamed.clone(),
                ..before.clone()
            }
        );
        assert_eq!(
            unlinked,
            Err(InspectError::UnlinkedCwd {
                path: renamed,
                dev: before.dev,
                ino: before.ino
            })
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_live_go_build_retains_standalone_default_cache() {
        use std::process::{Command, Stdio};

        // Go is optional for building Cublet. The synthetic tool matrix above
        // is unconditional, while this case exercises macOS live proc data.
        let Ok(version) = Command::new("go")
            .arg("version")
            .env("GOTOOLCHAIN", "local")
            .output()
        else {
            return;
        };
        assert!(version.status.success());
        let f = Fixture::new();
        let project = f.0.join("module");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("go.mod"), b"module fixture\ngo 1.18\n").unwrap();
        // Hold the parser on a synthetic, empty named pipe. No external
        // downloads or compiler subprocesses are needed to keep Go live.
        let fifo = project.join("held.go");
        let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let cache = f.0.join("Library/Caches/go-build");
        fs::create_dir_all(cache.join("ab")).unwrap();
        fs::write(cache.join("trim.txt"), b"0").unwrap();
        let mut child = Command::new("go")
            .arg("build")
            .current_dir(&project)
            .env("HOME", &f.0)
            .env("GOTOOLCHAIN", "local")
            .env("GOENV", "off")
            .env("GOWORK", "off")
            .env("GOFLAGS", "")
            .env("GOPROXY", "off")
            .env_remove("GOCACHE")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let uid = unsafe { libc::getuid() };
        let euid = unsafe { libc::geteuid() };
        let ps = format!("{} {euid} {uid} {euid} go build\n", child.id());
        let checked = check("go_build_cache", &cache, ps.as_bytes());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(disposition(checked), GuardDisposition::ObservedActive);
    }

    #[test]
    fn malformed_enumeration_and_unvalidated_owner_are_unknown() {
        let f = Fixture::new();
        for bytes in [
            b"".as_slice(),
            b"bad command\n",
            b"123\n",
            b"12 1 1 1 a\n12 1 1 1 b\n",
            b"-1 cmd\n",
        ] {
            assert!(enumerate(bytes, &f.provenance()).is_err());
        }
        fs::remove_file(f.0.join("Cargo.toml")).unwrap();
        assert!(Provenance::load("rust_target", &f.0.join("target")).is_err());
    }

    #[test]
    fn go_owner_is_validated_and_ownerless_global_cache_stays_unknown() {
        let f = Fixture::new();
        fs::write(f.0.join("go.mod"), b"module ownedfixture\n").unwrap();
        let cache = f.0.join("nested/go-build");
        fs::create_dir_all(cache.join("pkg")).unwrap();
        let provenance = Provenance::load("go_build_cache", &cache).unwrap();
        assert!(!provenance.cargo);
        assert_eq!(provenance.owner, f.0);
        let mut observation = Observation::default();
        let failure = evaluate(
            &provenance,
            Some(&f.0),
            &[os(b"consumer"), os(b"nested/go-build/pkg/input.a")],
            &mut observation,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(failure.disposition, GuardDisposition::ObservedActive);
        fs::remove_file(f.0.join("go.mod")).unwrap();
        // An isolated owned parent has no Go manifest in its bounded ancestry.
        // Typical host ancestors carry none; prove the test precondition rather
        // than assuming an unrelated /tmp or root manifest cannot exist.
        let parent_has_manifest =
            f.0.parent()
                .unwrap()
                .ancestors()
                .take(15)
                .any(|p| p.join("go.mod").exists() || p.join("go.work").exists());
        assert!(
            !parent_has_manifest,
            "owned fixture requires no unrelated ancestor Go manifest"
        );
        assert!(Provenance::load("go_build_cache", &cache).is_err());
        symlink("missing-module", f.0.join("go.mod")).unwrap();
        assert!(Provenance::load("go_build_cache", &cache).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_check_ignores_long_argument_but_detects_unopened_relative_operand() {
        use std::process::{Child, Command, Stdio};
        struct OwnedChild(Child);
        impl Drop for OwnedChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let f = Fixture::new();
        let long = format!("{}/suffix", "x".repeat(943));
        assert_eq!(long.len(), 950);
        for (arg, expected_active) in [
            ("target/debug/deps/input.o", true),
            ("unrelated.txt", false),
        ] {
            let mut child = OwnedChild(
                Command::new("/usr/bin/python3")
                    .args(["-c", "import sys; sys.stdin.read()", &long, arg])
                    .current_dir(&f.0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let pid = child.0.id() as i32;
            let mut native = Native::new().unwrap();
            let started = Instant::now();
            loop {
                if let Ok(argv) = native.argv(pid) {
                    if argv.last() == Some(&OsString::from(arg)) {
                        break;
                    }
                }
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "owned helper did not enter expected argv"
                );
                assert!(child.0.try_wait().unwrap().is_none(), "owned helper exited");
                std::thread::sleep(Duration::from_millis(10));
            }
            let uid = unsafe { libc::getuid() };
            let ps = format!("{pid} {uid} {uid} {uid} helper\n");
            let result = check("rust_target", &f.0.join("target"), ps.as_bytes());
            if expected_active {
                assert_eq!(disposition(result), GuardDisposition::ObservedActive);
            } else {
                assert_eq!(result.unwrap().inspected_current_user, 1);
            }
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "helper must remain live during observation"
            );
            assert_eq!(
                fs::read(f.0.join("target/debug/deps/input.o")).unwrap(),
                b"owned fixture"
            );
        }
    }
}
