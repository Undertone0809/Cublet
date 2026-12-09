//! Compact durable inventory: one direct-counter row per directory and a complete
//! ledger for observed multiply-linked objects. Ordinary files are not indexed.
//! Every verified result comes from a complete native metadata walk. Events
//! cannot authorize freshness, and ordinary files are never indexed.
use super::*;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use std::ffi::OsStr;
use std::sync::atomic::AtomicU64;

mod navigation_proof;

const STORE_VERSION: u32 = 5;
const LEGACY_STORE_VERSION: u32 = 4;
const MAX_ROWS: usize = 1_000_000;
const MAX_ALIAS_HINTS: usize = 65_536;
const MAX_DIRECT_PATCH: usize = 64;

#[cfg(test)]
thread_local! {
    // (full rollup builds, ordered full navigation comparisons) on this test thread.
    static FULL_NAV_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[derive(Clone, Default, Debug)]
pub(super) struct Diagnostics {
    pub metadata_entries: u64,
    pub dirty_directories: u64,
    pub reused_directories: u64,
    pub store_bytes: u64,
}
#[derive(Debug)]
#[allow(dead_code)] // Full materialization is reserved for cached views and tests.
pub(super) struct Prepared {
    pub directories: HashMap<String, DiskEntry>,
    pub large_files: Vec<DiskEntry>,
    pub allocated_bytes: u64,
    pub logical_bytes: u64,
    pub scanned_files: u64,
    pub scanned_directories: u64,
    pub diagnostics: Diagnostics,
    pub issues: Vec<DiskIssue>,
    pub issue_count: u64,
    pub coverage_complete: bool,
    pub persistence_error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Direct {
    device: u64,
    inode: u64,
    allocated: u64,
    own_allocated: u64,
    logical: u64,
    files: u64,
}
impl Direct {
    fn encode_array(&self) -> [u8; 48] {
        let mut bytes = [0; 48];
        for (slot, value) in bytes.chunks_exact_mut(8).zip([
            self.device,
            self.inode,
            self.allocated,
            self.own_allocated,
            self.logical,
            self.files,
        ]) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
    fn decode(data: &[u8]) -> Result<Self, String> {
        if data.len() != 48 {
            return Err("Invalid compact directory row".into());
        }
        let mut values = [0u64; 6];
        for (index, chunk) in data.chunks_exact(8).enumerate() {
            values[index] = u64::from_le_bytes(chunk.try_into().map_err(|_| "Invalid counter")?);
        }
        Ok(Self {
            device: values[0],
            inode: values[1],
            allocated: values[2],
            own_allocated: values[3],
            logical: values[4],
            files: values[5],
        })
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct File {
    path: PathBuf,
    device: u64,
    inode: u64,
    allocated: u64,
    logical: u64,
    links: u64,
}
#[cfg(test)]
impl File {
    fn new(path: &Path, meta: &InventoryMeta) -> Self {
        Self {
            path: path.to_path_buf(),
            device: meta.device,
            inode: meta.inode,
            allocated: meta.allocated,
            logical: meta.logical,
            links: meta.links,
        }
    }
}
#[derive(Default, Clone, Debug)]
struct Model {
    directories: BTreeMap<PathBuf, Direct>,
    aliases: BTreeMap<PathBuf, File>,
    exclusions: BTreeMap<PathBuf, (String, String)>,
}
impl Model {
    fn validate_scope(&self, roots: &[PathBuf], allow_protected: bool) -> Result<(), String> {
        let valid = |path: &Path| {
            path.is_absolute()
                && !path
                    .components()
                    .any(|component| matches!(component, std::path::Component::ParentDir))
                && roots.iter().any(|root| path.starts_with(root))
        };
        for path in self.directories.keys().chain(self.aliases.keys()) {
            if !valid(path) || excluded(path) || (!allow_protected && protected_path(path)) {
                return Err("Stored inventory path violates the scan scope".into());
            }
        }
        for path in self.exclusions.keys() {
            if !valid(path) {
                return Err("Stored exclusion path violates the scan scope".into());
            }
        }
        for path in self.aliases.keys() {
            if !path
                .parent()
                .is_some_and(|parent| self.directories.contains_key(parent))
            {
                return Err("Stored alias has no measured direct parent".into());
            }
        }
        for (path, direct) in &self.directories {
            if direct.own_allocated > direct.allocated {
                return Err("Invalid direct allocation counters".into());
            }
            if !roots.contains(path)
                && !path
                    .parent()
                    .is_some_and(|parent| self.directories.contains_key(parent))
            {
                return Err("Stored directory has no scope ancestor".into());
            }
        }
        if roots
            .iter()
            .any(|root| !self.directories.contains_key(root))
        {
            return Err("Stored inventory is missing a scope root".into());
        }
        Ok(())
    }
    fn cost(&self) -> usize {
        self.directories
            .keys()
            .map(|path| 256 + path.as_os_str().len() * 2)
            .sum::<usize>()
            + self
                .aliases
                .keys()
                .map(|path| 256 + path.as_os_str().len() * 2)
                .sum::<usize>()
            + self
                .exclusions
                .iter()
                .map(|(path, (kind, message))| {
                    128 + path.as_os_str().len() * 2 + kind.len() + message.len()
                })
                .sum::<usize>()
    }
    fn bounded(&self, limit: usize) -> bool {
        self.directories.len() + self.aliases.len() <= MAX_ROWS && self.cost() <= limit
    }
    fn prepare(&self, roots: &[PathBuf], mut diagnostics: Diagnostics) -> Result<Prepared, String> {
        let mut directories: HashMap<String, DiskEntry> = self
            .directories
            .iter()
            .map(|(path, direct)| {
                let mut row = new_entry(path, true);
                row.allocated_bytes = direct.allocated;
                row.logical_bytes = direct.logical;
                row.file_count = direct.files;
                row.directory_count = 1;
                row.complete = true;
                (row.path.clone(), row)
            })
            .collect();
        let mut owners = HashMap::<(u64, u64), &PathBuf>::new();
        let mut sizes = HashMap::new();
        for (path, file) in &self.aliases {
            if sizes
                .insert((file.device, file.inode), (file.allocated, file.logical))
                .is_some_and(|size| size != (file.allocated, file.logical))
            {
                return Err("Linked aliases disagree on inode size".into());
            }
            if owners.insert((file.device, file.inode), path).is_some() {
                let row = directories
                    .get_mut(&string(path.parent().ok_or("Alias has no parent")?))
                    .ok_or("Alias parent is absent")?;
                row.allocated_bytes = row
                    .allocated_bytes
                    .checked_sub(file.allocated)
                    .ok_or("Alias allocation mismatch")?;
                row.logical_bytes = row
                    .logical_bytes
                    .checked_sub(file.logical)
                    .ok_or("Alias logical size mismatch")?;
            }
        }
        let mut paths: Vec<_> = self.directories.keys().collect();
        paths.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        for path in paths {
            if roots.iter().any(|root| root == path) {
                continue;
            }
            let row = directories
                .get(&string(path))
                .ok_or("Missing summary")?
                .clone();
            let parent = directories
                .get_mut(&string(path.parent().ok_or("Directory has no parent")?))
                .ok_or("Directory parent is absent")?;
            parent.allocated_bytes = parent
                .allocated_bytes
                .checked_add(row.allocated_bytes)
                .ok_or("Counter overflow")?;
            parent.logical_bytes = parent
                .logical_bytes
                .checked_add(row.logical_bytes)
                .ok_or("Counter overflow")?;
            parent.file_count = parent
                .file_count
                .checked_add(row.file_count)
                .ok_or("Counter overflow")?;
            parent.directory_count = parent
                .directory_count
                .checked_add(row.directory_count)
                .ok_or("Counter overflow")?;
        }
        for excluded in self.exclusions.keys() {
            let mut ancestor = excluded.parent();
            while let Some(path) = ancestor {
                if let Some(row) = directories.get_mut(&string(path)) {
                    row.complete = false;
                }
                if roots.iter().any(|root| root == path) {
                    break;
                }
                ancestor = path.parent();
            }
        }
        let mut result = Prepared {
            directories,
            large_files: vec![],
            allocated_bytes: 0,
            logical_bytes: 0,
            scanned_files: 0,
            scanned_directories: 0,
            diagnostics: Diagnostics::default(),
            issues: self
                .exclusions
                .iter()
                .take(MAX_ISSUES)
                .map(|(path, (kind, message))| DiskIssue {
                    path: string(path),
                    kind: kind.clone(),
                    message: message.clone(),
                })
                .collect(),
            issue_count: self.exclusions.len() as u64,
            coverage_complete: self.exclusions.is_empty(),
            persistence_error: None,
        };
        for root in roots {
            let row = result
                .directories
                .get(&string(root))
                .ok_or("Scope root is absent")?;
            result.allocated_bytes = result
                .allocated_bytes
                .checked_add(row.allocated_bytes)
                .ok_or("Counter overflow")?;
            result.logical_bytes = result
                .logical_bytes
                .checked_add(row.logical_bytes)
                .ok_or("Counter overflow")?;
            result.scanned_files = result
                .scanned_files
                .checked_add(row.file_count)
                .ok_or("Counter overflow")?;
            result.scanned_directories = result
                .scanned_directories
                .checked_add(row.directory_count)
                .ok_or("Counter overflow")?;
        }
        diagnostics.reused_directories =
            self.directories
                .len()
                .saturating_sub(diagnostics.dirty_directories as usize) as u64;
        result.diagnostics = diagnostics;
        Ok(result)
    }
}
#[derive(Default, Debug, PartialEq, Eq)]
struct Totals {
    allocated: u64,
    logical: u64,
    files: u64,
    directories: u64,
}
impl Model {
    fn totals(&self) -> Result<Totals, String> {
        let mut totals = Totals {
            directories: self.directories.len() as u64,
            ..Totals::default()
        };
        for direct in self.directories.values() {
            totals.allocated = totals
                .allocated
                .checked_add(direct.allocated)
                .ok_or("Allocation overflow")?;
            totals.logical = totals
                .logical
                .checked_add(direct.logical)
                .ok_or("Logical size overflow")?;
            totals.files = totals
                .files
                .checked_add(direct.files)
                .ok_or("File count overflow")?;
        }
        let mut identities = HashMap::new();
        for file in self.aliases.values() {
            if let Some(previous) =
                identities.insert((file.device, file.inode), (file.allocated, file.logical))
            {
                if previous != (file.allocated, file.logical) {
                    return Err("Linked aliases disagree on inode size".into());
                }
                totals.allocated = totals
                    .allocated
                    .checked_sub(file.allocated)
                    .ok_or("Alias allocation mismatch")?;
                totals.logical = totals
                    .logical
                    .checked_sub(file.logical)
                    .ok_or("Alias logical size mismatch")?;
            }
        }
        Ok(totals)
    }
    fn checksum(&self, scope: &str, generation: &str) -> Result<String, String> {
        self.checksums(scope, generation, None)
            .map(|(fresh, _)| fresh)
    }

    fn checksums(
        &self,
        scope: &str,
        generation: &str,
        baseline: Option<(&str, &[DirectChange<'_>])>,
    ) -> Result<(String, Option<String>), String> {
        // Length-framed stable rows detect accidental counter/header corruption.
        // This is an integrity check, never an authorization boundary.
        let seeded = |generation: &str| {
            let mut hash = ContentChecksum::new();
            hash.field(scope.as_bytes());
            hash.field(generation.as_bytes());
            hash
        };
        let mut fresh = seeded(generation);
        let mut previous = baseline
            .filter(|(before, changes)| *before != generation || !changes.is_empty())
            .map(|(before, _)| seeded(before));
        let mut changes: Vec<_> = baseline
            .into_iter()
            .flat_map(|(_, changes)| changes)
            .collect();
        // The diff is produced in SQLite BINARY order. The v1 checksum has
        // always used Path ordering, which compares components (a/leaf < a-).
        changes.sort_unstable_by_key(|change| change.path);
        let mut changes = changes.into_iter().peekable();
        let both =
            |fresh: &mut ContentChecksum, previous: &mut Option<ContentChecksum>, bytes: &[u8]| {
                fresh.field(bytes);
                if let Some(previous) = previous {
                    previous.field(bytes);
                }
            };
        for (path, row) in &self.directories {
            both(&mut fresh, &mut previous, b"directory");
            both(
                &mut fresh,
                &mut previous,
                path.to_str().ok_or("Invalid cached path")?.as_bytes(),
            );
            let data = row.encode_array();
            fresh.field(&data);
            if let Some(previous) = &mut previous {
                match changes.peek() {
                    Some(change) if change.path.as_os_str() == path.as_os_str() => {
                        previous.field(&changes.next().unwrap().old.encode_array());
                    }
                    _ => previous.field(&data),
                }
            }
        }
        for (path, file) in &self.aliases {
            both(&mut fresh, &mut previous, b"alias");
            both(
                &mut fresh,
                &mut previous,
                path.to_str().ok_or("Invalid cached path")?.as_bytes(),
            );
            both(
                &mut fresh,
                &mut previous,
                &serde_json::to_vec(file).map_err(|e| e.to_string())?,
            );
        }
        for (path, (kind, message)) in &self.exclusions {
            both(&mut fresh, &mut previous, b"exclusion");
            both(
                &mut fresh,
                &mut previous,
                path.to_str().ok_or("Invalid cached path")?.as_bytes(),
            );
            both(&mut fresh, &mut previous, kind.as_bytes());
            both(&mut fresh, &mut previous, message.as_bytes());
        }
        let fresh = fresh.formatted();
        let previous = baseline.map(|_| previous.map_or_else(|| fresh.clone(), |h| h.formatted()));
        Ok((fresh, previous))
    }
}
#[derive(Clone, Copy)]
struct ContentChecksum(u64, u64);
impl ContentChecksum {
    fn new() -> Self {
        Self(0xcbf29ce484222325, 0x84222325cbf29ce4)
    }
    fn field(&mut self, bytes: &[u8]) {
        for byte in (bytes.len() as u64).to_le_bytes() {
            self.byte(byte);
        }
        for &byte in bytes {
            self.byte(byte);
        }
    }
    fn byte(&mut self, byte: u8) {
        self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        self.1 = (self.1 ^ u64::from(byte)).wrapping_mul(0x100000001c9);
    }
    fn word(&mut self, word: u64) {
        // The v5 navigation domain has fixed-width fields. Mix the full
        // word, rather than length-framing eight independent one-byte updates.
        self.0 = (self.0 ^ word)
            .rotate_left(27)
            .wrapping_mul(0x9e3779b185ebca87);
        self.1 = (self.1 ^ word)
            .rotate_left(31)
            .wrapping_mul(0xc2b2ae3d27d4eb4f);
    }
    fn finish(self) -> [u8; 16] {
        ((u128::from(self.0) << 64) | u128::from(self.1)).to_le_bytes()
    }
    fn formatted(self) -> String {
        format!("v1-{:016x}{:016x}", self.0, self.1)
    }
}

const NAV_ROOT: i64 = 0;
const NAV_BATCH: usize = 32;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rollup {
    allocated: u64,
    logical: u64,
    files: u64,
    directories: u64,
    complete: bool,
}
impl Rollup {
    fn add_child(&mut self, child: Self) -> Result<(), String> {
        let add = |a: u64, b: u64| a.checked_add(b).ok_or("Navigation counter overflow");
        self.allocated = add(self.allocated, child.allocated)?;
        self.logical = add(self.logical, child.logical)?;
        self.files = add(self.files, child.files)?;
        self.directories = add(self.directories, child.directories)?;
        self.complete &= child.complete;
        Ok(())
    }
    fn totals(self) -> [u8; 33] {
        let mut bytes = [0; 33];
        for (slot, value) in bytes[..32].chunks_exact_mut(8).zip([
            self.allocated,
            self.logical,
            self.files,
            self.directories,
        ]) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
        bytes[32] = u8::from(self.complete);
        bytes
    }
    fn entry(self, path: &Path) -> DiskEntry {
        let mut row = new_entry(path, true);
        row.allocated_bytes = self.allocated;
        row.logical_bytes = self.logical;
        row.file_count = self.files;
        row.directory_count = self.directories;
        row.complete = self.complete;
        row
    }
}

struct NavSeal {
    row_hash: ContentChecksum,
    wide_allocation: bool,
}
impl NavSeal {
    fn new(scope: &str, seed: &str, wide_allocation: bool) -> Self {
        let mut row_hash = ContentChecksum::new();
        row_hash.field(b"navigation-row-v5");
        row_hash.field(scope.as_bytes());
        row_hash.field(seed.as_bytes());
        Self {
            row_hash,
            wide_allocation,
        }
    }
    fn sortable_allocation(&self, value: u64) -> i64 {
        // Keep normal disk totals as literal SQLite INTEGERs. For the full
        // uint64 range, bias every value together to preserve DESC ordering.
        if self.wide_allocation {
            (value ^ (1 << 63)) as i64
        } else {
            value as i64
        }
    }
    fn rollup(&self, id: i64, parent: i64, name: &str, rollup: Rollup) -> [u8; 49] {
        let totals = rollup.totals();
        let mut hash = self.row_hash;
        hash.word(id as u64);
        hash.word(parent as u64);
        hash.field(name.as_bytes());
        hash.word(rollup.allocated);
        hash.word(rollup.logical);
        hash.word(rollup.files);
        hash.word(rollup.directories);
        hash.word(u64::from(rollup.complete));
        let mut bytes = [0; 49];
        bytes[..33].copy_from_slice(&totals);
        bytes[33..].copy_from_slice(&hash.finish());
        bytes
    }
}

fn legacy_header_seal(
    scope: &str,
    generation: &str,
    content: &str,
    seed: &str,
    cc: u32,
    wide_allocation: bool,
) -> String {
    // Original v5 headers can still authorize a full base-model verification,
    // but a stable row seal alone cannot authorize an indexed read.
    let mut hash = ContentChecksum::new();
    for field in [
        b"navigation-header-v5".as_slice(),
        scope.as_bytes(),
        generation.as_bytes(),
        content.as_bytes(),
        seed.as_bytes(),
        &cc.to_be_bytes(),
        &[u8::from(wide_allocation)],
    ] {
        hash.field(field);
    }
    format!("v1-{:016x}{:016x}", hash.0, hash.1)
}

fn header_seal(
    scope: &str,
    generation: &str,
    content: &str,
    seed: &str,
    cc: u32,
    wide_allocation: bool,
    membership: &[u8],
) -> String {
    navigation_proof::header_digest(&[
        b"navigation-membership-header-v1",
        scope.as_bytes(),
        generation.as_bytes(),
        content.as_bytes(),
        seed.as_bytes(),
        &cc.to_be_bytes(),
        &[u8::from(wide_allocation)],
        membership,
    ])
}

struct NavDraft<'a> {
    name: &'a str,
    id: i64,
    parent: i64,
    parent_index: Option<usize>,
    rollup: Rollup,
}
impl Model {
    fn navigation<'a>(&'a self, roots: &[PathBuf]) -> Result<Vec<NavDraft<'a>>, String> {
        #[cfg(test)]
        FULL_NAV_WORK.with(|work| {
            let (builds, comparisons) = work.get();
            work.set((builds + 1, comparisons));
        });
        let lookup_needed = !self.aliases.is_empty() || !self.exclusions.is_empty();
        let mut by_path = HashMap::<&Path, usize>::with_capacity(if lookup_needed {
            self.directories.len()
        } else {
            0
        });
        let mut ancestors: Vec<(&Path, usize)> = Vec::new();
        let mut ids = HashSet::with_capacity(self.directories.len());
        let mut rows: Vec<NavDraft<'a>> = Vec::with_capacity(self.directories.len());
        // The PathBuf ordering is intentional here (parents before descendants),
        // not the SQL BINARY order used for durable textual row comparisons.
        for (path, direct) in &self.directories {
            let is_root = roots.contains(path);
            let (parent_index, parent, name) = if is_root {
                (
                    None,
                    NAV_ROOT,
                    path.to_str().ok_or("Invalid navigation root")?,
                )
            } else {
                let parent_path = path.parent().ok_or("Missing navigation parent")?;
                while ancestors
                    .last()
                    .is_some_and(|(ancestor, _)| *ancestor != parent_path)
                {
                    ancestors.pop();
                }
                let parent = ancestors.last().ok_or("Missing navigation parent")?.1;
                (
                    Some(parent),
                    rows[parent].id,
                    path.file_name()
                        .and_then(OsStr::to_str)
                        .ok_or("Invalid navigation name")?,
                )
            };
            let mut hash = ContentChecksum::new();
            hash.field(&parent.to_le_bytes());
            hash.field(name.as_bytes());
            let mut id = (hash.0 & i64::MAX as u64) as i64;
            while id == NAV_ROOT || !ids.insert(id) {
                id = id.wrapping_add(1) & i64::MAX;
            }
            if lookup_needed {
                by_path.insert(path, rows.len());
            }
            ancestors.push((path, rows.len()));
            rows.push(NavDraft {
                name,
                id,
                parent,
                parent_index,
                rollup: Rollup {
                    allocated: direct.allocated,
                    logical: direct.logical,
                    files: direct.files,
                    directories: 1,
                    complete: true,
                },
            });
        }
        let mut owners = HashSet::new();
        for file in self.aliases.values() {
            if !owners.insert((file.device, file.inode)) {
                let index = *by_path
                    .get(file.path.parent().ok_or("Alias has no parent")?)
                    .ok_or("Alias parent is absent")?;
                let rollup = &mut rows[index].rollup;
                rollup.allocated = rollup
                    .allocated
                    .checked_sub(file.allocated)
                    .ok_or("Alias allocation mismatch")?;
                rollup.logical = rollup
                    .logical
                    .checked_sub(file.logical)
                    .ok_or("Alias logical size mismatch")?;
            }
        }
        for excluded in self.exclusions.keys() {
            let mut ancestor = excluded.parent();
            while let Some(path) = ancestor {
                if let Some(&index) = by_path.get(path) {
                    rows[index].rollup.complete = false;
                }
                if roots.iter().any(|root| root == path) {
                    break;
                }
                ancestor = path.parent();
            }
        }
        for index in (0..rows.len()).rev() {
            if let Some(parent) = rows[index].parent_index {
                let child = rows[index].rollup;
                rows[parent].rollup.add_child(child)?;
            }
        }
        rows.sort_unstable_by_key(|row| row.id);
        Ok(rows)
    }
}
#[derive(Debug)]
pub(super) struct AuditCommit {
    pub diagnostics: Diagnostics,
    pub persistence_error: Option<String>,
}
#[derive(Debug)]
pub(super) struct CachedLayer {
    pub summary: DiskEntry,
    pub entries: Vec<DiskEntry>,
    pub detail_complete: bool,
    pub treemap_directories: Vec<DiskEntry>,
}

#[allow(clippy::too_many_arguments)] // Explicit cache identity and policy; no live traversal.
pub(super) fn cached_layer(
    path: &Path,
    scope: &str,
    roots: &[PathBuf],
    allow: bool,
    budget: u64,
    scan_id: &str,
    requested: &Path,
) -> Result<Option<CachedLayer>, String> {
    if !roots.iter().any(|root| requested.starts_with(root))
        || requested
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        || excluded(requested)
        || (!allow && protected_path(requested))
    {
        return Ok(None);
    }
    let file_limit = (working_limit(budget) as u64).saturating_mul(3);
    let result = read_inventory(path, file_limit, |connection, version| {
        if version == STORE_VERSION {
            let Some(saved) = published_navigation_header(connection, scope, scan_id)? else {
                return Ok(None);
            };
            if let Some((root, _)) = saved.membership.filter(|_| {
                !roots.iter().any(|root| {
                    roots
                        .iter()
                        .any(|other| other != root && root.starts_with(other))
                })
            }) {
                let reader = NavReader::new(scope, &saved, root);
                let layer = indexed_layer(connection, &reader, roots, requested);
                if layer.is_err() {
                    // Raw page corruption need not advance SQLite's commit
                    // counter. A damaged row read fails closed and the next
                    // verified audit must compare the full index to repair it.
                    note_navigation_repair(path);
                }
                return layer;
            }
            // Old v5 has no row membership commitment. Verify the full base
            // model, like v4. This projection also supports nested roots as
            // display children without folding them into their parents' totals.
        }
        let Some(loaded) = load_model(connection, scope, working_limit(budget), Some(scan_id))?
        else {
            return Ok(None);
        };
        legacy_layer(loaded, roots, allow, requested)
    });
    Ok(result.unwrap_or(None))
}

fn legacy_layer(
    loaded: Model,
    roots: &[PathBuf],
    allow: bool,
    requested: &Path,
) -> Result<Option<CachedLayer>, String> {
    if loaded.validate_scope(roots, allow).is_err() {
        return Ok(None);
    }
    let prepared = match loaded.prepare(roots, Diagnostics::default()) {
        Ok(prepared) => prepared,
        Err(_) => return Ok(None),
    };
    let Some(summary) = prepared.directories.get(&string(requested)).cloned() else {
        return Ok(None);
    };
    let mut direct: Vec<_> = prepared
        .directories
        .values()
        .filter(|row| Path::new(&row.path).parent() == Some(requested))
        .cloned()
        .collect();
    direct.sort_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });
    let direct_count = direct.len();
    let mut entries = Vec::new();
    let mut bytes = 0usize;
    for row in direct {
        let cost = 192 + row.path.len().saturating_mul(3);
        if entries.len() < RESERVED_DIRECT_DIRECTORIES
            && bytes.saturating_add(cost) <= RESERVED_DIRECT_INDEX_BYTES
        {
            bytes += cost;
            entries.push(row);
        }
    }
    let detail_complete = entries.len() == direct_count;
    let parents: HashSet<_> = entries.iter().map(|row| row.path.as_str()).collect();
    let mut deeper: Vec<_> = prepared
        .directories
        .values()
        .filter(|row| parents.contains(row.parent_path.as_str()))
        .cloned()
        .collect();
    deeper.sort_by(|a, b| {
        b.allocated_bytes
            .cmp(&a.allocated_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut deeper_bytes = 0usize;
    for row in deeper.into_iter().take(MAX_SHALLOW_DIRECTORY_ROWS) {
        let cost = 192 + row.path.len().saturating_mul(3);
        if deeper_bytes.saturating_add(cost) <= MAX_SHALLOW_BYTES {
            deeper_bytes += cost;
            entries.push(row);
        }
    }
    let mut base = entries.clone();
    base.push(summary.clone());
    let treemap_directories =
        treemap_extra_rows(&[string(requested)], &base, prepared.directories.values());
    Ok(Some(CachedLayer {
        summary,
        entries,
        detail_complete,
        treemap_directories,
    }))
}
fn working_limit(budget: u64) -> usize {
    (if budget <= 32 * MIB {
        64 * MIB
    } else if budget <= 128 * MIB {
        128 * MIB
    } else {
        192 * MIB
    }) as usize
}

// One metadata layer is accumulated on the traversal worker. Ordinary files
// require only checked scalar additions: no shared lock and no retained path.
struct Recording {
    model: Mutex<Model>,
    failed: AtomicBool,
    entries: AtomicU64,
    active: AtomicU64,
    estimated: AtomicU64,
    limit: usize,
    known_links: HashSet<(u64, u64)>,
}
#[derive(Clone)]
pub(super) struct Recorder(Arc<Recording>);
pub(super) struct Layer {
    recording: Arc<Recording>,
    path: Option<PathBuf>,
    direct: Direct,
    aliases: Vec<File>,
    entries: u64,
    merged: bool,
}
impl Recording {
    fn reserve(&self, bytes: u64) -> bool {
        if self.failed.load(Ordering::Relaxed) {
            return false;
        }
        if self
            .estimated
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes)
            > self.limit as u64
        {
            self.failed.store(true, Ordering::Relaxed);
            return false;
        }
        true
    }
}
impl Recorder {
    fn new(limit: usize, known_links: HashSet<(u64, u64)>) -> Self {
        Self(Arc::new(Recording {
            model: Mutex::new(Model::default()),
            failed: AtomicBool::new(false),
            entries: AtomicU64::new(0),
            active: AtomicU64::new(0),
            estimated: AtomicU64::new((known_links.len() * 64) as u64),
            limit,
            known_links,
        }))
    }
    pub fn layer(&self, path: &Path, meta: &InventoryMeta) -> Layer {
        self.0.active.fetch_add(1, Ordering::Relaxed);
        if !meta.directory || meta.symlink || path.to_str().is_none() {
            self.mark_incomplete();
        }
        self.0.reserve((256 + path.as_os_str().len() * 2) as u64);
        Layer {
            recording: self.0.clone(),
            path: Some(path.to_path_buf()),
            direct: Direct {
                device: meta.device,
                inode: meta.inode,
                allocated: meta.allocated,
                own_allocated: meta.allocated,
                logical: 0,
                files: 0,
            },
            aliases: vec![],
            entries: 1,
            merged: false,
        }
    }
    fn merge_locked(&self, model: &mut Model, mut layer: Layer) {
        layer.merged = true;
        if !Arc::ptr_eq(&self.0, &layer.recording) || self.0.failed.load(Ordering::Relaxed) {
            self.mark_incomplete();
            return;
        }
        if model
            .directories
            .len()
            .saturating_add(model.aliases.len())
            .saturating_add(layer.aliases.len())
            >= MAX_ROWS
        {
            self.mark_incomplete();
            return;
        }
        let Some(path) = layer.path.take() else {
            self.mark_incomplete();
            return;
        };
        if model
            .directories
            .insert(path, layer.direct.clone())
            .is_some()
        {
            self.mark_incomplete();
            return;
        }
        for file in layer.aliases.drain(..) {
            if model.aliases.insert(file.path.clone(), file).is_some() {
                self.mark_incomplete();
                return;
            }
        }
        self.0.entries.fetch_add(layer.entries, Ordering::Relaxed);
    }
    #[cfg(test)]
    pub fn merge(&self, layer: Layer) {
        let Ok(mut model) = self.0.model.lock() else {
            self.mark_incomplete();
            return;
        };
        self.merge_locked(&mut model, layer);
    }
    pub fn merge_batch(&self, layers: &mut Vec<Layer>) {
        if layers.is_empty() {
            return;
        }
        let Ok(mut model) = self.0.model.lock() else {
            self.mark_incomplete();
            layers.clear();
            return;
        };
        for layer in layers.drain(..) {
            self.merge_locked(&mut model, layer);
        }
    }
    pub fn exclude(&self, path: &Path, kind: &str, message: &str) {
        if self.0.failed.load(Ordering::Relaxed) {
            return;
        }
        if !matches!(kind, "cloud-excluded" | "permission-excluded") {
            self.mark_incomplete();
            return;
        }
        let cost = 128 + path.as_os_str().len() * 2 + kind.len() + message.len();
        if !self.0.reserve(cost as u64) {
            return;
        }
        let Ok(mut model) = self.0.model.lock() else {
            self.mark_incomplete();
            return;
        };
        model
            .exclusions
            .insert(path.to_path_buf(), (kind.into(), message.into()));
    }
    pub fn mark_incomplete(&self) {
        self.0.failed.store(true, Ordering::Relaxed);
    }
}
impl Layer {
    #[cfg(test)]
    pub fn observe(&mut self, path: &Path, meta: &InventoryMeta) {
        if self.recording.failed.load(Ordering::Relaxed) {
            return;
        }
        if path.parent() != self.path.as_deref() || path.to_str().is_none() {
            self.recording.failed.store(true, Ordering::Relaxed);
            return;
        }
        Self::observe_counters(
            &self.recording,
            &mut self.direct,
            &mut self.entries,
            &mut self.aliases,
            meta,
            || path.to_path_buf(),
        );
    }
    pub fn observe_child(&mut self, name: &OsStr, meta: &InventoryMeta) {
        // The producer validated a single native component. UTF-8 remains
        // mandatory for persistence, while a lossy display is still allowed.
        if self.recording.failed.load(Ordering::Relaxed) {
            return;
        }
        let Some(parent) = self.path.as_deref() else {
            self.recording.failed.store(true, Ordering::Relaxed);
            return;
        };
        let Some(name) = name.to_str() else {
            self.recording.failed.store(true, Ordering::Relaxed);
            return;
        };
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            self.recording.failed.store(true, Ordering::Relaxed);
            return;
        }
        // Borrow disjoint fields via a closure that is only called for aliases.
        Self::observe_counters(
            &self.recording,
            &mut self.direct,
            &mut self.entries,
            &mut self.aliases,
            meta,
            || parent.join(name),
        );
    }
    fn observe_counters(
        recording: &Recording,
        direct: &mut Direct,
        entries: &mut u64,
        aliases: &mut Vec<File>,
        meta: &InventoryMeta,
        alias_path: impl FnOnce() -> PathBuf,
    ) {
        if meta.directory {
            recording.failed.store(true, Ordering::Relaxed);
            return;
        }
        let Some(allocated) = direct.allocated.checked_add(meta.allocated) else {
            recording.failed.store(true, Ordering::Relaxed);
            return;
        };
        let Some(logical) = direct.logical.checked_add(meta.logical) else {
            recording.failed.store(true, Ordering::Relaxed);
            return;
        };
        let Some(files) = direct.files.checked_add(1) else {
            recording.failed.store(true, Ordering::Relaxed);
            return;
        };
        direct.allocated = allocated;
        direct.logical = logical;
        direct.files = files;
        *entries += 1;
        if meta.links > 1 || recording.known_links.contains(&(meta.device, meta.inode)) {
            let path = alias_path();
            if !recording.reserve((256 + path.as_os_str().len() * 2) as u64) {
                return;
            }
            aliases.push(File {
                path,
                device: meta.device,
                inode: meta.inode,
                allocated: meta.allocated,
                logical: meta.logical,
                links: meta.links,
            });
        }
    }
}
impl Drop for Layer {
    fn drop(&mut self) {
        self.recording.active.fetch_sub(1, Ordering::Relaxed);
        if !self.merged {
            self.recording.failed.store(true, Ordering::Relaxed);
        }
    }
}

pub(super) struct Session {
    path: PathBuf,
    scope: String,
    roots: Vec<PathBuf>,
    budget: u64,
    recorder: Recorder,
    baseline: bool,
    replace_store: bool,
    allow_protected: bool,
}
impl Session {
    pub fn begin_audit(
        path: &Path,
        scope: &str,
        roots: &[PathBuf],
        allow_protected: bool,
        budget: u64,
        reuse: bool,
    ) -> Result<Self, String> {
        if budget < MIB {
            return Err("Metadata inventory store budget is too small".into());
        }
        let limit = working_limit(budget);
        // A previous payload cannot establish freshness. Read only bounded
        // compatibility headers and optional bounded ID hints; every directory and
        // alias is measured from current native metadata below.
        let header = if reuse {
            probe_header(path, scope, budget)
        } else {
            Ok(None)
        };
        let replace_store = header.is_err()
            || (reuse && header.as_ref().is_ok_and(Option::is_none) && path.exists())
            || fs::symlink_metadata(path)
                .is_ok_and(|meta| meta.len() > budget.saturating_sub(budget / 32 + 64 * 1024) / 2);
        let hints = header.ok().flatten();
        let has_baseline = hints.is_some();
        Ok(Self {
            path: path.to_path_buf(),
            scope: scope.into(),
            roots: roots.to_vec(),
            budget,
            recorder: Recorder::new(limit, hints.unwrap_or_default()),
            baseline: has_baseline,
            replace_store,
            allow_protected,
        })
    }
    pub fn has_baseline(&self) -> bool {
        self.baseline
    }
    pub fn recorder(&self) -> Recorder {
        self.recorder.clone()
    }
    pub fn finish_audit(&mut self, run: &Run) -> Result<Option<AuditCommit>, String> {
        if self.recorder.0.failed.load(Ordering::Relaxed)
            || self.recorder.0.active.load(Ordering::Relaxed) != 0
            || run.cancelled.load(Ordering::Relaxed)
            || run.measurement_gap.load(Ordering::Relaxed)
        {
            return Ok(None);
        }
        let model = std::mem::take(
            &mut *self
                .recorder
                .0
                .model
                .lock()
                .map_err(|_| "Metadata inventory recorder poisoned")?,
        );
        model.validate_scope(&self.roots, self.allow_protected)?;
        let totals = model.totals()?;
        let entries = self.recorder.0.entries.load(Ordering::Relaxed);
        let mut diagnostics = Diagnostics {
            metadata_entries: entries,
            dirty_directories: model.directories.len() as u64,
            reused_directories: 0,
            store_bytes: 0,
        };
        if diagnostics.metadata_entries
            != totals
                .files
                .checked_add(totals.directories)
                .ok_or("Metadata count overflow")?
        {
            return Err("Metadata layers do not cover their measured counters".into());
        }
        let measured = run
            .snapshot
            .lock()
            .map_err(|_| "Native scan counters unavailable")?;
        if totals.files != measured.scanned_files
            || totals.directories != measured.scanned_directories
        {
            return Err(
                "Metadata inventory does not cover every node accepted by the native traversal"
                    .into(),
            );
        }
        if totals.allocated != measured.allocated_bytes || totals.logical != measured.logical_bytes
        {
            return Err("Metadata inventory bytes disagree with the native traversal".into());
        }
        let generation = measured.scan_id.clone();
        drop(measured);
        let persistence_error = match save(
            &self.path,
            &self.scope,
            &model,
            &self.roots,
            &generation,
            self.budget,
            self.replace_store,
        ) {
            Ok(true) => {
                diagnostics.reused_directories = model.directories.len() as u64;
                diagnostics.dirty_directories = 0;
                None
            }
            Ok(false) => None,
            Err(error) => Some(error),
        };
        diagnostics.store_bytes = allocated_store_bytes(&self.path);
        Ok(Some(AuditCommit {
            diagnostics,
            persistence_error,
        }))
    }
}

fn sqlite_companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn open(path: &Path, budget: u64) -> Result<Connection, String> {
    for suffix in ["-journal", "-wal", "-shm"] {
        let companion = sqlite_companion(path, suffix);
        if let Ok(meta) = fs::symlink_metadata(companion) {
            if !meta.file_type().is_file() || meta.nlink() != 1 {
                return Err("Invalid incremental store companion".into());
            }
        }
    }
    let mut is_new = true;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_file() || meta.nlink() != 1 || meta.len() > budget {
            return Err("Invalid incremental inventory store".into());
        }
        is_new = meta.len() == 0;
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    connection
        .busy_timeout(Duration::from_millis(100))
        .map_err(|e| e.to_string())?;
    if is_new {
        connection
            .pragma_update(None, "page_size", 8192)
            .map_err(|e| e.to_string())?;
    }
    connection.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF; PRAGMA cache_size=-32768;").map_err(|e| e.to_string())?;
    let page_size: u64 = connection
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err("Invalid SQLite page size".into());
    }
    let pages = budget.saturating_sub(budget / 32 + 64 * 1024) / 2 / page_size;
    let page_count: u64 = connection
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if page_count > pages {
        return Err("Existing inventory exceeds the journal-safe cache envelope".into());
    }
    connection
        .pragma_update(None, "max_page_count", pages)
        .map_err(|e| e.to_string())?;
    let maximum: u64 = connection
        .pragma_query_value(None, "max_page_count", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if maximum > pages {
        return Err("SQLite did not accept the bounded store allowance".into());
    }
    Ok(connection)
}
fn probe_header(
    path: &Path,
    scope: &str,
    budget: u64,
) -> Result<Option<HashSet<(u64, u64)>>, String> {
    // Close the reader before releasing physical cache-block accounting.
    let _storage = cache_storage_lock()
        .lock()
        .map_err(|_| "Cache storage coordinator poisoned")?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if !metadata.file_type().is_file() || metadata.nlink() != 1 || metadata.len() > budget {
        return Err("Invalid compact inventory header path".into());
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    connection
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN;")
        .map_err(|e| e.to_string())?;
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if !matches!(version, STORE_VERSION | LEGACY_STORE_VERSION) {
        return Ok(None);
    }
    let header = |key: &str, maximum: usize| -> Result<Option<String>, String> {
        connection
            .query_row(
                "SELECT value FROM metadata WHERE key=?1 AND length(CAST(value AS BLOB))<=?2",
                params![key, maximum],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())
    };
    if header("scope", 16 * 1024)?.as_deref() != Some(scope) {
        return Ok(None);
    }
    let Some(generation) = header("generation", 512)? else {
        return Ok(None);
    };
    let Some(checksum) = header("checksum", 35)? else {
        return Ok(None);
    };
    if generation.is_empty() || !valid_checksum(&checksum) {
        return Ok(None);
    }
    // Optional old IDs only decide which CURRENT metadata records to retain.
    // Never decode old directory counters or trust old alias sizes/paths here.
    #[derive(Deserialize)]
    struct AliasHint {
        device: u64,
        inode: u64,
        links: u64,
    }
    let mut hints = HashSet::new();
    let mut statement = connection
        .prepare("SELECT length(CAST(data AS BLOB)),data FROM aliases LIMIT ?1")
        .map_err(|e| e.to_string())?;
    let mut rows = statement
        .query(params![MAX_ALIAS_HINTS + 1])
        .map_err(|e| e.to_string())?;
    let mut count = 0usize;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        count += 1;
        let length: usize = row.get(0).map_err(|e| e.to_string())?;
        if count > MAX_ALIAS_HINTS || length > 32 * 1024 {
            // The current audit visits every object regardless of hint coverage.
            // A valid large historical ledger must not force database replacement.
            return Ok(Some(hints));
        }
        let data: String = row.get(1).map_err(|e| e.to_string())?;
        let hint: AliasHint = serde_json::from_str(&data).map_err(|e| e.to_string())?;
        if hint.inode == 0 || hint.links == 0 {
            return Err("Invalid optional alias identity hint".into());
        }
        hints.insert((hint.device, hint.inode));
    }
    Ok(Some(hints))
}
#[cfg(test)]
fn load(path: &Path, scope: &str, limit: usize) -> Result<Option<Model>, String> {
    load_generation(path, scope, limit, None)
}
#[cfg(test)]
type ReaderHook = (PathBuf, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static READER_HOOK: OnceLock<Mutex<Option<ReaderHook>>> = OnceLock::new();
#[cfg(test)]
fn load_generation(
    path: &Path,
    scope: &str,
    limit: usize,
    generation: Option<&str>,
) -> Result<Option<Model>, String> {
    read_inventory(path, (limit as u64).saturating_mul(3), |connection, _| {
        load_model(connection, scope, limit, generation)
    })
}

fn read_inventory<T>(
    path: &Path,
    budget: u64,
    read: impl FnOnce(&Connection, u32) -> Result<Option<T>, String>,
) -> Result<Option<T>, String> {
    // Declare before Connection: reverse drop order closes every SQLite handle
    // before eviction may unlink the store and stop accounting its blocks.
    let _storage = cache_storage_lock()
        .lock()
        .map_err(|_| "Cache storage coordinator poisoned")?;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if !meta.file_type().is_file() || meta.nlink() != 1 || meta.len() > budget {
        return Err("Invalid incremental inventory store".into());
    }
    for suffix in ["-journal", "-wal", "-shm"] {
        let companion = sqlite_companion(path, suffix);
        match fs::symlink_metadata(companion) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
            // A published DELETE-mode generation has no sidecars. Do not
            // open them for cache navigation or infer crash/WAL durability.
            Ok(_) => return Ok(None),
        }
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    #[cfg(test)]
    {
        let hook = READER_HOOK
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap()
            .take_if(|(expected, _)| expected == path);
        if let Some((_, callback)) = hook {
            callback();
        }
    }
    connection
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; BEGIN;")
        .map_err(|e| e.to_string())?;
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if !matches!(version, STORE_VERSION | LEGACY_STORE_VERSION) {
        return Ok(None);
    }
    // Reading user_version in this explicit transaction establishes the
    // rollback-journal SHARED lock before observing the raw file header.
    read(&connection, version)
}

fn load_model(
    connection: &Connection,
    scope: &str,
    limit: usize,
    generation: Option<&str>,
) -> Result<Option<Model>, String> {
    let health: String = connection
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if health != "ok" {
        return Err("Incremental inventory integrity check failed".into());
    }
    let saved_scope: Option<String> = connection
        .query_row("SELECT value FROM metadata WHERE key='scope'", [], |r| {
            r.get(0)
        })
        .optional()
        .map_err(|e| e.to_string())?;
    if saved_scope.as_deref() != Some(scope) {
        return Ok(None);
    }
    let saved_generation: String = connection
        .query_row(
            "SELECT value FROM metadata WHERE key='generation'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if saved_generation.is_empty()
        || saved_generation.len() > 512
        || generation.is_some_and(|expected| saved_generation != expected)
    {
        return Ok(None);
    }
    let checksum: String = connection
        .query_row(
            "SELECT value FROM metadata WHERE key='checksum'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !valid_checksum(&checksum) {
        return Err("Invalid compact content checksum".into());
    }
    let mut model = Model::default();
    let mut statement = connection
        .prepare("SELECT path,data FROM directories")
        .map_err(|e| e.to_string())?;
    let mut rows = statement.query([]).map_err(|e| e.to_string())?;
    let mut bytes = 0usize;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let path: String = row.get(0).map_err(|e| e.to_string())?;
        let data: Vec<u8> = row.get(1).map_err(|e| e.to_string())?;
        bytes = bytes.saturating_add(path.len() * 2 + 256);
        if bytes > limit || model.directories.len() >= MAX_ROWS {
            return Err("Incremental directory store exceeds its allowance".into());
        }
        let direct = Direct::decode(&data)?;
        if !Path::new(&path).is_absolute() || direct.inode == 0 {
            return Err("Invalid incremental directory identity".into());
        }
        model.directories.insert(PathBuf::from(path), direct);
    }
    let mut statement = connection
        .prepare("SELECT path,data FROM aliases")
        .map_err(|e| e.to_string())?;
    let mut rows = statement.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let saved_path: String = row.get(0).map_err(|e| e.to_string())?;
        let data: String = row.get(1).map_err(|e| e.to_string())?;
        bytes = bytes.saturating_add(data.len() * 2 + 256);
        if bytes > limit || model.directories.len() + model.aliases.len() >= MAX_ROWS {
            return Err("Incremental alias store exceeds its allowance".into());
        }
        let file: File = serde_json::from_str(&data).map_err(|e| e.to_string())?;
        if !file.path.is_absolute()
            || file.links == 0
            || file.path.to_str() != Some(saved_path.as_str())
        {
            return Err("Invalid incremental alias identity".into());
        }
        model.aliases.insert(file.path.clone(), file);
    }
    let mut statement = connection
        .prepare("SELECT path,kind,message FROM exclusions")
        .map_err(|e| e.to_string())?;
    let mut rows = statement.query([]).map_err(|e| e.to_string())?;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let path: String = row.get(0).map_err(|e| e.to_string())?;
        let kind: String = row.get(1).map_err(|e| e.to_string())?;
        let message: String = row.get(2).map_err(|e| e.to_string())?;
        bytes = bytes.saturating_add(path.len() * 2 + kind.len() + message.len() + 128);
        if bytes > limit || !matches!(kind.as_str(), "cloud-excluded" | "permission-excluded") {
            return Err("Invalid exclusion ledger".into());
        }
        model
            .exclusions
            .insert(PathBuf::from(path), (kind, message));
    }
    if !model.bounded(limit) {
        return Err("Compact inventory exceeded its allowance".into());
    }
    if model.checksum(scope, &saved_generation)? != checksum {
        return Err("Compact inventory content checksum mismatch".into());
    }
    Ok(Some(model))
}
fn valid_checksum(value: &str) -> bool {
    value.len() == 35
        && value.starts_with("v1-")
        && value.as_bytes()[3..].iter().all(u8::is_ascii_hexdigit)
}

fn change_counter(connection: &Connection, allow_empty: bool) -> Result<u32, String> {
    use rusqlite::ffi;
    let mut header = [0u8; 28];
    // Use the live SQLite file rather than opening a second descriptor. Closing
    // another descriptor on this inode can release the process's POSIX locks.
    // The handle/pointer remain owned by the borrowed connection, all C calls
    // are synchronous, and xRead receives exactly the writable buffer length.
    unsafe {
        let mut file: *mut ffi::sqlite3_file = std::ptr::null_mut();
        let status = ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_FILE_POINTER,
            (&mut file as *mut *mut ffi::sqlite3_file).cast(),
        );
        if status != ffi::SQLITE_OK || file.is_null() || (*file).pMethods.is_null() {
            return Err("Incremental inventory SQLite file is unavailable".into());
        }
        let methods = &*(*file).pMethods;
        let read = methods
            .xRead
            .ok_or("Incremental inventory SQLite read is unavailable")?;
        let status = read(file, header.as_mut_ptr().cast(), header.len() as i32, 0);
        if status != ffi::SQLITE_OK {
            if allow_empty && status == ffi::SQLITE_IOERR_SHORT_READ {
                let mut size = -1;
                if methods
                    .xFileSize
                    .is_some_and(|f| f(file, &mut size) == ffi::SQLITE_OK)
                    && size == 0
                {
                    return Ok(0);
                }
            }
            return Err(format!(
                "Cannot read incremental inventory SQLite header ({status})"
            ));
        }
    }
    if &header[..16] != SQLITE_MAGIC || header[18] != 1 || header[19] != 1 {
        return Err("Invalid rollback-journal SQLite header".into());
    }
    Ok(u32::from_be_bytes(header[24..28].try_into().unwrap()))
}

fn metadata_value(
    connection: &Connection,
    key: &str,
    maximum: usize,
) -> Result<Option<String>, String> {
    connection
        .prepare_cached(
            "SELECT value FROM metadata WHERE key=?1 AND length(CAST(value AS BLOB))<=?2",
        )
        .map_err(|e| e.to_string())?
        .query_row(params![key, maximum], |row| row.get(0))
        .optional()
        .map_err(|e| e.to_string())
}

fn published_navigation_header(
    connection: &Connection,
    scope: &str,
    generation: &str,
) -> Result<Option<SavedNavigation>, String> {
    if generation.is_empty()
        || metadata_value(connection, "scope", 16 * 1024)?.as_deref() != Some(scope)
        || metadata_value(connection, "generation", 512)?.as_deref() != Some(generation)
    {
        return Ok(None);
    }
    let cc = change_counter(connection, false)?;
    verified_navigation_header(connection, scope, generation, cc)
}

struct SavedNavigation {
    content: String,
    seed: String,
    wide_allocation: bool,
    membership: Option<(navigation_proof::Root, usize)>,
}

fn verified_navigation_header(
    connection: &Connection,
    scope: &str,
    generation: &str,
    cc: u32,
) -> Result<Option<SavedNavigation>, String> {
    let Some(expected) = metadata_value(connection, "change_counter", 10)? else {
        return Ok(None);
    };
    if expected.parse::<u32>() != Ok(cc) {
        return Ok(None);
    }
    let Some(content) = metadata_value(connection, "checksum", 35)? else {
        return Ok(None);
    };
    let Some(seed) = metadata_value(connection, "nav_checksum", 35)? else {
        return Ok(None);
    };
    let wide_allocation = match metadata_value(connection, "nav_wide", 1)?.as_deref() {
        Some("0") => false,
        Some("1") => true,
        _ => return Ok(None),
    };
    if !valid_checksum(&content) || !valid_checksum(&seed) {
        return Ok(None);
    }
    let bytes = navigation_proof::read_root(connection)?;
    let expected = match &bytes {
        Some(bytes) => header_seal(
            scope,
            generation,
            &content,
            &seed,
            cc,
            wide_allocation,
            bytes,
        ),
        None => legacy_header_seal(scope, generation, &content, &seed, cc, wide_allocation),
    };
    if metadata_value(connection, "nav_header", 35)?.as_deref() != Some(expected.as_str()) {
        return Ok(None);
    }
    let membership = bytes.as_ref().map(navigation_proof::decode_root);
    if membership
        .as_ref()
        .is_some_and(|(_, count)| *count > MAX_ROWS)
    {
        return Ok(None);
    }
    Ok(Some(SavedNavigation {
        content,
        seed,
        wide_allocation,
        membership,
    }))
}

struct NavReader {
    seal: NavSeal,
    membership: navigation_proof::Membership,
}

impl NavReader {
    fn new(scope: &str, saved: &SavedNavigation, root: navigation_proof::Root) -> Self {
        Self {
            seal: NavSeal::new(scope, &saved.seed, saved.wide_allocation),
            membership: navigation_proof::Membership::new(root),
        }
    }
}

// Only a navigation read that has already matched the published header can
// request this repair. Keep a small process-local hint while the failed
// read-only connection closes, rather than mutating published data on reads.
static NAVIGATION_REPAIRS: Mutex<VecDeque<PathBuf>> = Mutex::new(VecDeque::new());

fn note_navigation_repair(path: &Path) {
    if let Ok(mut paths) = NAVIGATION_REPAIRS.lock() {
        if !paths.iter().any(|previous| previous == path) {
            if paths.len() == 256 {
                paths.pop_front();
            }
            paths.push_back(path.to_path_buf());
        }
    }
}

#[derive(Clone, Debug)]
struct NavNode {
    id: i64,
    path: PathBuf,
    rollup: Rollup,
}

fn nav_decode(
    connection: &Connection,
    row: &Row<'_>,
    reader: &NavReader,
    parent: i64,
    name: &str,
) -> Result<(i64, Rollup), String> {
    let id: i64 = row.get(0).map_err(|e| e.to_string())?;
    let allocated: i64 = row.get(2).map_err(|e| e.to_string())?;
    let blob = row
        .get_ref(3)
        .map_err(|e| e.to_string())?
        .as_blob()
        .map_err(|e| e.to_string())?;
    if id <= 0 || id == parent || blob.len() != 49 || blob[32] > 1 {
        return Err("Invalid navigation rollup".into());
    }
    let value = |i| u64::from_le_bytes(blob[i..i + 8].try_into().unwrap());
    let rollup = Rollup {
        allocated: value(0),
        logical: value(8),
        files: value(16),
        directories: value(24),
        complete: blob[32] == 1,
    };
    let seal = &reader.seal;
    if rollup.directories == 0
        || rollup.directories > MAX_ROWS as u64
        || (!seal.wide_allocation && rollup.allocated > i64::MAX as u64)
        || seal.sortable_allocation(rollup.allocated) != allocated
        || seal.rollup(id, parent, name, rollup).as_slice() != blob
    {
        return Err("Invalid navigation row checksum".into());
    }
    reader
        .membership
        .verify(connection, id, parent, name, allocated, blob)?;
    Ok((id, rollup))
}

fn nav_lookup(
    connection: &Connection,
    reader: &NavReader,
    parent: i64,
    name: &str,
    path: PathBuf,
) -> Result<Option<NavNode>, String> {
    let mut statement = connection.prepare_cached("SELECT id,name,total_allocated,rollup FROM nav_nodes INDEXED BY idx_nav_lookup WHERE parent_id=?1 AND name=?2")
        .map_err(|e| e.to_string())?;
    let mut rows = statement
        .query(params![parent, name])
        .map_err(|e| e.to_string())?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let actual = row
        .get_ref(1)
        .map_err(|e| e.to_string())?
        .as_str()
        .map_err(|e| e.to_string())?;
    if actual != name {
        return Err("Invalid navigation lookup index".into());
    }
    let (id, rollup) = nav_decode(connection, row, reader, parent, name)?;
    Ok(Some(NavNode { id, path, rollup }))
}

struct ChildCursor {
    parent: NavNode,
    remaining: u64,
    queued: VecDeque<NavNode>,
    after: Option<(i64, String)>,
}
impl ChildCursor {
    fn new(parent: NavNode) -> Self {
        Self {
            remaining: parent.rollup.directories - 1,
            parent,
            queued: VecDeque::new(),
            after: None,
        }
    }
    fn fill(
        &mut self,
        connection: &Connection,
        reader: &NavReader,
        query: &str,
        bindings: impl rusqlite::Params,
    ) -> Result<(), String> {
        let mut statement = connection
            .prepare_cached(query)
            .map_err(|e| e.to_string())?;
        let mut rows = statement.query(bindings).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let name = row
                .get_ref(1)
                .map_err(|e| e.to_string())?
                .as_str()
                .map_err(|e| e.to_string())?;
            if name.is_empty()
                || name == "."
                || name == ".."
                || name.bytes().any(|b| b == b'/' || b == 0)
            {
                return Err("Invalid navigation child name".into());
            }
            let parent = &self.parent;
            let (id, rollup) = nav_decode(connection, row, reader, parent.id, name)?;
            let allocated = reader.seal.sortable_allocation(rollup.allocated);
            if rollup.allocated > parent.rollup.allocated
                || rollup.logical > parent.rollup.logical
                || rollup.files > parent.rollup.files
                || (parent.rollup.complete && !rollup.complete)
                || self.after.as_ref().is_some_and(|(bytes, last)| {
                    allocated > *bytes || (allocated == *bytes && name <= last.as_str())
                })
            {
                return Err("Invalid navigation child ordering or totals".into());
            }
            self.after = Some((allocated, name.into()));
            self.queued.push_back(NavNode {
                id,
                path: parent.path.join(name),
                rollup,
            });
        }
        Ok(())
    }
    fn next(
        &mut self,
        connection: &Connection,
        reader: &NavReader,
        batch: usize,
    ) -> Result<Option<NavNode>, String> {
        if self.queued.is_empty() && self.remaining > 0 {
            // Two indexed searches give exact keyset pagination for mixed
            // DESC/ASC keys, including arbitrarily many equal-size siblings.
            const FIRST: &str = "SELECT id,name,total_allocated,rollup FROM nav_nodes INDEXED BY idx_nav_parent WHERE parent_id=?1 ORDER BY total_allocated DESC,name ASC LIMIT ?2";
            const SAME: &str = "SELECT id,name,total_allocated,rollup FROM nav_nodes INDEXED BY idx_nav_parent WHERE parent_id=?1 AND total_allocated=?2 AND name>?3 ORDER BY name ASC LIMIT ?4";
            const LOWER: &str = "SELECT id,name,total_allocated,rollup FROM nav_nodes INDEXED BY idx_nav_parent WHERE parent_id=?1 AND total_allocated<?2 ORDER BY total_allocated DESC,name ASC LIMIT ?3";
            let parent = self.parent.id;
            if let Some((bytes, name)) = self.after.clone() {
                self.fill(
                    connection,
                    reader,
                    SAME,
                    params![parent, bytes, name, batch],
                )?;
                if self.queued.len() < batch {
                    let limit = batch - self.queued.len();
                    self.fill(connection, reader, LOWER, params![parent, bytes, limit])?;
                }
            } else {
                self.fill(connection, reader, FIRST, params![parent, batch])?;
            }
        }
        let Some(row) = self.queued.pop_front() else {
            return if self.remaining == 0 {
                Ok(None)
            } else {
                Err("Incomplete navigation child rows".into())
            };
        };
        self.remaining = self
            .remaining
            .checked_sub(row.rollup.directories)
            .ok_or("Invalid navigation descendant count")?;
        if self.remaining == 0 && !self.queued.is_empty() {
            return Err("Excess navigation child rows".into());
        }
        Ok(Some(row))
    }
}

struct Frontier {
    row: NavNode,
    depth: usize,
    siblings: Option<ChildCursor>,
    expand_only: bool,
}
impl PartialEq for Frontier {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Frontier {}
impl PartialOrd for Frontier {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Frontier {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Compare raw path text, not PathBuf component ordering, to match v4.
        self.row
            .rollup
            .allocated
            .cmp(&other.row.rollup.allocated)
            .then_with(|| {
                other
                    .row
                    .path
                    .as_os_str()
                    .as_encoded_bytes()
                    .cmp(self.row.path.as_os_str().as_encoded_bytes())
            })
    }
}
struct NavFrontier<'a> {
    connection: &'a Connection,
    reader: &'a NavReader,
    heap: std::collections::BinaryHeap<Frontier>,
}
impl<'a> NavFrontier<'a> {
    fn new(connection: &'a Connection, reader: &'a NavReader) -> Self {
        Self {
            connection,
            reader,
            heap: std::collections::BinaryHeap::new(),
        }
    }
    fn expand(&mut self, parent: NavNode, depth: usize) {
        if parent.rollup.directories > 1 {
            // The parent total is an upper bound for all of its children.
            self.heap.push(Frontier {
                row: parent,
                depth,
                siblings: None,
                expand_only: true,
            });
        }
    }
    fn push_next(&mut self, mut children: ChildCursor, depth: usize) -> Result<(), String> {
        // Keep only the first sibling for a newly opened branch. A wide
        // frontier may never need to read beyond that branch's head.
        let batch = if children.after.is_none() {
            1
        } else {
            NAV_BATCH
        };
        if let Some(row) = children.next(self.connection, self.reader, batch)? {
            self.heap.push(Frontier {
                row,
                depth,
                siblings: Some(children),
                expand_only: false,
            });
        }
        Ok(())
    }
    fn next(&mut self) -> Result<Option<(NavNode, usize)>, String> {
        while let Some(node) = self.heap.pop() {
            if node.expand_only {
                self.push_next(ChildCursor::new(node.row), node.depth + 1)?;
            } else {
                if let Some(siblings) = node.siblings {
                    self.push_next(siblings, node.depth)?;
                }
                return Ok(Some((node.row, node.depth)));
            }
        }
        Ok(None)
    }
}

fn indexed_layer(
    connection: &Connection,
    reader: &NavReader,
    roots: &[PathBuf],
    requested: &Path,
) -> Result<Option<CachedLayer>, String> {
    let Some(root) = roots.iter().find(|root| requested.starts_with(root)) else {
        return Ok(None);
    };
    let Some(mut node) = nav_lookup(
        connection,
        reader,
        NAV_ROOT,
        root.to_str().ok_or("Invalid scope root")?,
        root.clone(),
    )?
    else {
        return Err("Missing indexed scope root".into());
    };
    for component in requested
        .strip_prefix(root)
        .map_err(|e| e.to_string())?
        .components()
    {
        let std::path::Component::Normal(name) = component else {
            return Ok(None);
        };
        let Some(next) = nav_lookup(
            connection,
            reader,
            node.id,
            name.to_str().ok_or("Invalid requested path")?,
            node.path.join(name),
        )?
        else {
            return Ok(None);
        };
        node = next;
    }
    if node.path.as_os_str() != requested.as_os_str() {
        return Ok(None);
    }
    let summary = node.rollup.entry(&node.path);
    let mut entries = Vec::new();
    let mut direct_bytes = 0usize;
    let mut detail_complete = true;
    let mut direct = ChildCursor::new(node.clone());
    let mut grandchildren = NavFrontier::new(connection, reader);
    while direct.remaining > 0 {
        if entries.len() == RESERVED_DIRECT_DIRECTORIES
            || RESERVED_DIRECT_INDEX_BYTES.saturating_sub(direct_bytes)
                < 192 + summary.path.len().saturating_mul(3)
        {
            detail_complete = false;
            break;
        }
        let Some(child) = direct.next(connection, reader, NAV_BATCH)? else {
            break;
        };
        let row = child.rollup.entry(&child.path);
        let cost = 192 + row.path.len().saturating_mul(3);
        if direct_bytes.saturating_add(cost) <= RESERVED_DIRECT_INDEX_BYTES {
            grandchildren.expand(child, 1);
            direct_bytes += cost;
            entries.push(row);
        } else {
            detail_complete = false;
        }
    }
    let mut deeper_bytes = 0usize;
    for _ in 0..MAX_SHALLOW_DIRECTORY_ROWS {
        if MAX_SHALLOW_BYTES.saturating_sub(deeper_bytes)
            < 192 + summary.path.len().saturating_mul(3)
        {
            break;
        }
        let Some((child, _)) = grandchildren.next()? else {
            break;
        };
        let row = child.rollup.entry(&child.path);
        let cost = 192 + row.path.len().saturating_mul(3);
        if deeper_bytes.saturating_add(cost) <= MAX_SHALLOW_BYTES {
            deeper_bytes += cost;
            entries.push(row);
        }
    }

    let existing: HashSet<_> = entries.iter().map(|row| row.path.as_str()).collect();
    let mut treemap_directories = Vec::new();
    let mut frontier = NavFrontier::new(connection, reader);
    frontier.expand(node, 0);
    let mut treemap_bytes = 0usize;
    while treemap_directories.len() < MAX_TREEMAP_ROWS {
        if MAX_TREEMAP_BYTES.saturating_sub(treemap_bytes) < 96 {
            break;
        }
        let Some((child, depth)) = frontier.next()? else {
            break;
        };
        if child.rollup.allocated == 0 {
            break;
        }
        let path = child.path.to_str().ok_or("Invalid navigation path")?;
        if !existing.contains(path) {
            let row = child.rollup.entry(&child.path);
            let cost = entry_bytes(&row);
            if treemap_bytes.saturating_add(cost) > MAX_TREEMAP_BYTES {
                // It cannot cost less to add this node and a descendant later.
                continue;
            }
            treemap_bytes += cost;
            treemap_directories.push(row);
        }
        if depth < 3 {
            frontier.expand(child, depth);
        }
    }
    Ok(Some(CachedLayer {
        summary,
        entries,
        detail_complete,
        treemap_directories,
    }))
}

const BASE_TABLES: &str = "CREATE TABLE IF NOT EXISTS metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS directories(path TEXT PRIMARY KEY,data BLOB NOT NULL) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS aliases(path TEXT PRIMARY KEY,data TEXT NOT NULL) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS exclusions(path TEXT PRIMARY KEY,kind TEXT NOT NULL,message TEXT NOT NULL) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS nav_nodes(id INTEGER PRIMARY KEY,parent_id INTEGER NOT NULL,name TEXT NOT NULL,total_allocated INTEGER NOT NULL,rollup BLOB NOT NULL);";
const NAV_LOOKUP_INDEX: &str = "CREATE UNIQUE INDEX idx_nav_lookup ON nav_nodes(parent_id,name)";
const NAV_PARENT_INDEX: &str =
    "CREATE INDEX idx_nav_parent ON nav_nodes(parent_id,total_allocated DESC,name ASC)";

fn valid_navigation_indexes(connection: &Connection) -> Result<bool, String> {
    connection
        .query_row(
            "SELECT count(*)=2 FROM sqlite_schema WHERE type='index' AND tbl_name='nav_nodes'
             AND ((name='idx_nav_lookup' AND sql=?1) OR (name='idx_nav_parent' AND sql=?2))",
            params![NAV_LOOKUP_INDEX, NAV_PARENT_INDEX],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())
}

fn ordered_paths<T>(rows: &BTreeMap<PathBuf, T>) -> Result<Vec<(&str, &T)>, String> {
    let mut rows: Vec<_> = rows
        .iter()
        .map(|(path, value)| Ok((path.to_str().ok_or("Invalid cached path")?, value)))
        .collect::<Result<_, String>>()?;
    rows.sort_unstable_by(|(a, _), (b, _)| a.as_bytes().cmp(b.as_bytes()));
    Ok(rows)
}

#[derive(Default)]
struct Diff<K> {
    deleted: Vec<K>,
    upserted: Vec<usize>,
}
impl<K> Diff<K> {
    fn len(&self) -> usize {
        self.deleted.len() + self.upserted.len()
    }
}

fn merge_diff<T, K: Default>(
    connection: &Connection,
    query: &str,
    fresh: &[T],
    max_edit: usize,
    compare: impl Fn(&Row<'_>, &T) -> Result<std::cmp::Ordering, String>,
    mut same_value: impl FnMut(&Row<'_>, &T) -> bool,
    deleted_key: impl Fn(&Row<'_>) -> Result<K, String>,
) -> Result<Option<Diff<K>>, String> {
    let mut statement = connection.prepare(query).map_err(|e| e.to_string())?;
    let mut rows = statement.query([]).map_err(|e| e.to_string())?;
    let mut diff = Diff::default();
    let mut before = rows.next().map_err(|e| e.to_string())?;
    let mut i = 0;
    loop {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match (before, fresh.get(i)) {
            (Some(old), Some(new)) => match compare(old, new)? {
                Less => {
                    diff.deleted.push(deleted_key(old)?);
                    before = rows.next().map_err(|e| e.to_string())?;
                }
                Equal => {
                    if !same_value(old, new) {
                        diff.upserted.push(i);
                    }
                    before = rows.next().map_err(|e| e.to_string())?;
                    i += 1;
                }
                Greater => {
                    diff.upserted.push(i);
                    i += 1;
                }
            },
            (Some(old), None) => {
                diff.deleted.push(deleted_key(old)?);
                before = rows.next().map_err(|e| e.to_string())?;
            }
            (None, Some(_)) => {
                diff.upserted.push(i);
                i += 1;
            }
            (None, None) => break,
        }
        if diff.len() > max_edit {
            return Ok(None);
        }
    }
    Ok(Some(diff))
}
fn compare_path<T>(row: &Row<'_>, fresh: &(&str, T)) -> Result<std::cmp::Ordering, String> {
    let column = row.get_ref(0).map_err(|e| e.to_string())?;
    let rusqlite::types::ValueRef::Text(old) = column else {
        return Err("Invalid cached key column type".into());
    };
    Ok(old.cmp(fresh.0.as_bytes()))
}
fn get_path(row: &Row<'_>) -> Result<String, String> {
    row.get(0).map_err(|e| e.to_string())
}
fn blob_eq(row: &Row<'_>, column: usize, expected: &[u8]) -> bool {
    row.get_ref(column)
        .ok()
        .and_then(|value| value.as_blob().ok())
        == Some(expected)
}
fn text_eq(row: &Row<'_>, column: usize, expected: &str) -> bool {
    matches!(row.get_ref(column), Ok(rusqlite::types::ValueRef::Text(bytes)) if bytes == expected.as_bytes())
}

struct BaseDiffs {
    directories: Diff<String>,
    aliases: Diff<String>,
    exclusions: Diff<String>,
}
impl BaseDiffs {
    fn len(&self) -> usize {
        self.directories.len() + self.aliases.len() + self.exclusions.len()
    }
}

struct Diffs {
    base: BaseDiffs,
    navigation: Diff<i64>,
}

struct DirectChange<'a> {
    path: &'a Path,
    old: Direct,
    fresh: &'a Direct,
}

struct SaveRows<'a> {
    directories: Vec<(&'a str, &'a Direct)>,
    aliases: Vec<(&'a str, String)>,
    exclusions: Vec<(&'a str, &'a (String, String))>,
}
impl<'a> SaveRows<'a> {
    fn len(&self) -> usize {
        self.directories.len() + self.aliases.len() + self.exclusions.len()
    }
    fn base_diff(
        &self,
        connection: &Connection,
        budget: usize,
        mut changes: Option<&mut Vec<DirectChange<'a>>>,
    ) -> Result<Option<BaseDiffs>, String> {
        let Some(directories) = merge_diff(
            connection,
            "SELECT path,data FROM directories ORDER BY path COLLATE BINARY",
            &self.directories,
            budget,
            compare_path,
            |row, (path, fresh)| {
                let old = row.get_ref(1).ok().and_then(|value| value.as_blob().ok());
                if old == Some(fresh.encode_array().as_slice()) {
                    return true;
                }
                if let Some(changes) = changes.as_deref_mut() {
                    if let Some(old) = old.and_then(|blob| Direct::decode(blob).ok()) {
                        changes.push(DirectChange {
                            path: Path::new(*path),
                            old,
                            fresh,
                        });
                    }
                }
                false
            },
            get_path,
        )?
        else {
            return Ok(None);
        };
        let budget = budget - directories.len();
        let Some(aliases) = merge_diff(
            connection,
            "SELECT path,data FROM aliases ORDER BY path COLLATE BINARY",
            &self.aliases,
            budget,
            compare_path,
            |row, (_, data)| text_eq(row, 1, data),
            get_path,
        )?
        else {
            return Ok(None);
        };
        let budget = budget - aliases.len();
        let Some(exclusions) = merge_diff(
            connection,
            "SELECT path,kind,message FROM exclusions ORDER BY path COLLATE BINARY",
            &self.exclusions,
            budget,
            compare_path,
            |row, (_, (kind, message))| text_eq(row, 1, kind) && text_eq(row, 2, message),
            get_path,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(BaseDiffs {
            directories,
            aliases,
            exclusions,
        }))
    }

    fn nav_diff(
        connection: &Connection,
        navigation: &[NavDraft<'_>],
        seal: &NavSeal,
        budget: usize,
    ) -> Result<Option<Diff<i64>>, String> {
        #[cfg(test)]
        FULL_NAV_WORK.with(|work| {
            let (builds, comparisons) = work.get();
            work.set((builds, comparisons + 1));
        });
        merge_diff(
            connection,
            "SELECT id,parent_id,name,total_allocated,rollup FROM nav_nodes ORDER BY id",
            navigation,
            budget,
            |row, fresh| {
                Ok(row
                    .get::<_, i64>(0)
                    .map_err(|e| e.to_string())?
                    .cmp(&fresh.id))
            },
            |row, fresh| {
                row.get::<_, i64>(1).ok() == Some(fresh.parent)
                    && text_eq(row, 2, fresh.name)
                    && row.get::<_, i64>(3).ok()
                        == Some(seal.sortable_allocation(fresh.rollup.allocated))
                    && blob_eq(
                        row,
                        4,
                        &seal.rollup(fresh.id, fresh.parent, fresh.name, fresh.rollup),
                    )
            },
            |row| row.get(0).map_err(|e| e.to_string()),
        )
    }

    fn write(
        &self,
        connection: &Connection,
        navigation: &[NavDraft<'_>],
        seal: &NavSeal,
        diffs: Option<&Diffs>,
        rebuild_indexes: bool,
    ) -> Result<(), String> {
        if rebuild_indexes || diffs.is_none() {
            connection
                .execute_batch(
                    "DROP INDEX IF EXISTS idx_nav_lookup; DROP INDEX IF EXISTS idx_nav_parent;",
                )
                .map_err(|error| error.to_string())?;
        }
        // For partial updates, delete old key/index entries before assigning
        // their replacements. Unchanged rows never reach write statements.
        if let Some(diff) = diffs {
            if !rebuild_indexes && diff.base.len() + diff.navigation.len() == 0 {
                return Ok(());
            }
            delete_keys(
                connection,
                "DELETE FROM directories WHERE path=?1",
                &diff.base.directories.deleted,
            )?;
            delete_keys(
                connection,
                "DELETE FROM aliases WHERE path=?1",
                &diff.base.aliases.deleted,
            )?;
            delete_keys(
                connection,
                "DELETE FROM exclusions WHERE path=?1",
                &diff.base.exclusions.deleted,
            )?;
            delete_keys(
                connection,
                "DELETE FROM nav_nodes WHERE id=?1",
                &diff.navigation.deleted,
            )?;
        } else {
            connection.execute_batch("DELETE FROM directories; DELETE FROM aliases; DELETE FROM exclusions; DELETE FROM nav_nodes;")
                .map_err(|e| e.to_string())?;
        }
        fn write_rows<T, K>(
            connection: &Connection,
            insert: &str,
            upsert: &str,
            all: &[T],
            diff: Option<&Diff<K>>,
            mut run: impl FnMut(&mut rusqlite::Statement<'_>, &T) -> rusqlite::Result<usize>,
        ) -> Result<(), String> {
            if let Some(diff) = diff {
                if diff.upserted.is_empty() {
                    return Ok(());
                }
                let mut stmt = connection.prepare(upsert).map_err(|e| e.to_string())?;
                for &i in &diff.upserted {
                    run(&mut stmt, &all[i]).map_err(|e| e.to_string())?;
                }
            } else {
                if all.is_empty() {
                    return Ok(());
                }
                let mut stmt = connection.prepare(insert).map_err(|e| e.to_string())?;
                for row in all {
                    run(&mut stmt, row).map_err(|e| e.to_string())?;
                }
            }
            Ok(())
        }
        // Bulk rewrites emptied every table, so no per-row UPSERT conflict
        // path is needed. Delta writes still need UPDATE and INSERT semantics.
        write_rows(
            connection,
            "INSERT INTO directories VALUES(?1,?2)",
            "INSERT INTO directories VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET data=excluded.data",
            &self.directories,
            diffs.map(|diff| &diff.base.directories),
            |stmt, (path, data)| stmt.execute(params![path, data.encode_array()]),
        )?;
        write_rows(
            connection,
            "INSERT INTO aliases VALUES(?1,?2)",
            "INSERT INTO aliases VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET data=excluded.data",
            &self.aliases,
            diffs.map(|diff| &diff.base.aliases),
            |stmt, (path, data)| stmt.execute(params![path, data]),
        )?;
        write_rows(
            connection,
            "INSERT INTO exclusions VALUES(?1,?2,?3)",
            "INSERT INTO exclusions VALUES(?1,?2,?3) ON CONFLICT(path) DO UPDATE SET kind=excluded.kind,message=excluded.message",
            &self.exclusions,
            diffs.map(|diff| &diff.base.exclusions),
            |stmt, (path, (kind, message))| stmt.execute(params![path, kind, message]),
        )?;
        write_rows(
            connection,
            "INSERT INTO nav_nodes VALUES(?1,?2,?3,?4,?5)",
            "INSERT INTO nav_nodes VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET parent_id=excluded.parent_id,name=excluded.name,total_allocated=excluded.total_allocated,rollup=excluded.rollup",
            navigation,
            diffs.map(|diff| &diff.navigation),
            |stmt, row| stmt.execute(params![row.id, row.parent, row.name, seal.sortable_allocation(row.rollup.allocated), seal.rollup(row.id, row.parent, row.name, row.rollup)]),
        )?;
        if rebuild_indexes || diffs.is_none() {
            for sql in [NAV_LOOKUP_INDEX, NAV_PARENT_INDEX] {
                connection.execute(sql, []).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}
fn delete_keys<K: rusqlite::ToSql>(
    connection: &Connection,
    query: &str,
    keys: &[K],
) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut statement = connection.prepare(query).map_err(|e| e.to_string())?;
    for key in keys {
        statement.execute(params![key]).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[derive(Default)]
struct RollupDelta {
    allocated: i128,
    logical: i128,
    files: i128,
}

impl RollupDelta {
    fn add(&mut self, other: &Self) {
        // At most MAX_DIRECT_PATCH differences of two u64 values are added.
        self.allocated += other.allocated;
        self.logical += other.logical;
        self.files += other.files;
    }

    fn apply(self, rollup: Rollup) -> Result<Rollup, String> {
        let update = |value: u64, delta| {
            u64::try_from(i128::from(value) + delta)
                .map_err(|_| "Navigation counter overflow".to_string())
        };
        Ok(Rollup {
            allocated: update(rollup.allocated, self.allocated)?,
            logical: update(rollup.logical, self.logical)?,
            files: update(rollup.files, self.files)?,
            ..rollup
        })
    }
}

struct NavPatch<'a> {
    id: i64,
    parent: i64,
    name: &'a str,
    rollup: Rollup,
    allocation_changed: bool,
}

fn navigation_patches<'a>(
    connection: &Connection,
    model: &Model,
    roots: &[PathBuf],
    changes: &[DirectChange<'a>],
    reader: &NavReader,
) -> Result<Option<Vec<NavPatch<'a>>>, String> {
    if changes.is_empty() {
        return Ok(Some(Vec::new()));
    }
    // Alias ownership has not changed. Confirm changed directories can still
    // bear all the original local deductions, just as a full build would.
    if !model.aliases.is_empty() {
        let mut available: HashMap<_, _> = changes
            .iter()
            .map(|change| (change.path, (change.fresh.allocated, change.fresh.logical)))
            .collect();
        let mut owners = HashSet::new();
        for file in model.aliases.values() {
            if !owners.insert((file.device, file.inode)) {
                let parent = file.path.parent().ok_or("Alias has no parent")?;
                if let Some((allocated, logical)) = available.get_mut(parent) {
                    *allocated = allocated
                        .checked_sub(file.allocated)
                        .ok_or("Alias allocation mismatch")?;
                    *logical = logical
                        .checked_sub(file.logical)
                        .ok_or("Alias logical size mismatch")?;
                }
            }
        }
    }

    let is_root = |path: &Path| roots.iter().any(|root| root.as_path() == path);
    let mut deltas = BTreeMap::<&Path, RollupDelta>::new();
    for DirectChange { path, old, fresh } in changes {
        let delta = RollupDelta {
            allocated: i128::from(fresh.allocated) - i128::from(old.allocated),
            logical: i128::from(fresh.logical) - i128::from(old.logical),
            files: i128::from(fresh.files) - i128::from(old.files),
        };
        if delta.allocated == 0 && delta.logical == 0 && delta.files == 0 {
            continue;
        }
        for ancestor in (*path).ancestors() {
            deltas.entry(ancestor).or_default().add(&delta);
            if is_root(ancestor) {
                break;
            }
        }
    }
    if deltas.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut measured_roots = HashSet::new();
    let mut wide_allocation = false;
    let mut ids = HashMap::with_capacity(deltas.len());
    let mut patches = Vec::new();
    for (path, delta) in deltas {
        let root = is_root(path);
        let (parent, name) = if root {
            (NAV_ROOT, path.to_str().ok_or("Invalid navigation root")?)
        } else {
            let Some(&parent) = path.parent().and_then(|parent| ids.get(parent)) else {
                return Ok(None);
            };
            let name = path
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or("Invalid navigation name")?;
            (parent, name)
        };
        let Some(node) = nav_lookup(connection, reader, parent, name, path.to_path_buf())? else {
            return Ok(None);
        };
        ids.insert(path, node.id);
        let rollup = delta.apply(node.rollup)?;
        if root {
            measured_roots.insert(path);
        }
        wide_allocation |= rollup.allocated > i64::MAX as u64;
        if rollup != node.rollup {
            patches.push(NavPatch {
                id: node.id,
                parent,
                name,
                rollup,
                allocation_changed: rollup.allocated != node.rollup.allocated,
            });
        }
    }
    // Every directory rolls into a root with checked, nonnegative counters.
    // If the previous encoding was wide, an untouched root could still need it.
    if reader.seal.wide_allocation && !wide_allocation {
        for root in roots {
            if !measured_roots.contains(root.as_path()) {
                let name = root.to_str().ok_or("Invalid navigation root")?;
                let Some(node) = nav_lookup(connection, reader, NAV_ROOT, name, root.clone())?
                else {
                    return Ok(None);
                };
                if node.rollup.allocated > i64::MAX as u64 {
                    wide_allocation = true;
                    break;
                }
            }
        }
    }
    Ok((wide_allocation == reader.seal.wide_allocation).then_some(patches))
}

fn write_direct_patch(
    connection: &Connection,
    seal: &NavSeal,
    changes: &[DirectChange<'_>],
    patches: &[NavPatch<'_>],
) -> Result<(), String> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut direct = connection
        .prepare("UPDATE directories SET data=?1 WHERE path=?2")
        .map_err(|error| error.to_string())?;
    for change in changes {
        let path = change.path.to_str().ok_or("Invalid cached path")?;
        if direct
            .execute(params![change.fresh.encode_array(), path])
            .map_err(|error| error.to_string())?
            != 1
        {
            return Err("Missing direct directory during navigation patch".into());
        }
    }
    for patch in patches {
        let data = seal.rollup(patch.id, patch.parent, patch.name, patch.rollup);
        let rows = if patch.allocation_changed {
            connection
                .prepare_cached("UPDATE nav_nodes SET rollup=?1,total_allocated=?2 WHERE id=?3")
                .and_then(|mut statement| {
                    statement.execute(params![
                        data,
                        seal.sortable_allocation(patch.rollup.allocated),
                        patch.id
                    ])
                })
        } else {
            connection
                .prepare_cached("UPDATE nav_nodes SET rollup=?1 WHERE id=?2")
                .and_then(|mut statement| statement.execute(params![data, patch.id]))
        }
        .map_err(|error| error.to_string())?;
        if rows != 1 {
            return Err("Missing rollup during navigation patch".into());
        }
    }
    Ok(())
}

fn save(
    path: &Path,
    scope: &str,
    model: &Model,
    roots: &[PathBuf],
    generation: &str,
    budget: u64,
    replace_store: bool,
) -> Result<bool, String> {
    if generation.is_empty() || generation.len() > 512 || scope.len() > 16 * 1024 {
        return Err("Invalid audited generation or scope identity".into());
    }
    let rows = SaveRows {
        directories: ordered_paths(&model.directories)?,
        aliases: ordered_paths(&model.aliases)?
            .into_iter()
            .map(|(path, file)| {
                serde_json::to_string(file)
                    .map(|data| (path, data))
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?,
        exclusions: ordered_paths(&model.exclusions)?,
    };
    // Replacement can unlink an existing store. Validate the fresh checksum
    // and navigation before that irreversible step.
    let replacement = if replace_store {
        Some((model.checksum(scope, generation)?, model.navigation(roots)?))
    } else {
        None
    };
    let _storage = cache_storage_lock()
        .lock()
        .map_err(|_| "Cache storage coordinator poisoned")?;
    reserve_incremental_bytes(path, budget)?;
    if replace_store {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if !meta.file_type().is_file() || meta.nlink() != 1 {
                return Err("Invalid compact inventory store path".into());
            }
            fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        for suffix in ["-journal", "-wal", "-shm"] {
            let companion = sqlite_companion(path, suffix);
            if let Ok(meta) = fs::symlink_metadata(&companion) {
                if !meta.file_type().is_file() || meta.nlink() != 1 {
                    return Err("Invalid compact store companion".into());
                }
                fs::remove_file(companion).map_err(|e| e.to_string())?;
            }
        }
    }
    let mut connection = open(path, budget)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let prior_cc = change_counter(&transaction, true)?;
    let commit_cc = prior_cc.wrapping_add(1);
    let version: u32 = transaction
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    transaction
        .execute_batch(BASE_TABLES)
        .and_then(|()| transaction.execute_batch(navigation_proof::SCHEMA))
        .map_err(|e| e.to_string())?;
    let same_scope = version == STORE_VERSION
        && metadata_value(&transaction, "scope", 16 * 1024)?.as_deref() == Some(scope);
    let saved_seed = if same_scope {
        metadata_value(&transaction, "nav_checksum", 35)
            .ok()
            .flatten()
            .filter(|seed| valid_checksum(seed))
    } else {
        None
    };
    let comparable = saved_seed.is_some() && valid_navigation_indexes(&transaction)?;
    let needs_repair = NAVIGATION_REPAIRS
        .lock()
        .map_or(true, |paths| paths.iter().any(|previous| previous == path));
    let mut base = None;
    let mut changes = Vec::new();
    let mut baseline = None;
    if comparable && !needs_repair {
        if let Some(previous) = metadata_value(&transaction, "generation", 512)
            .ok()
            .flatten()
            .filter(|value| !value.is_empty())
        {
            if let Ok(Some(saved)) =
                verified_navigation_header(&transaction, scope, &previous, prior_cc)
            {
                if let Some((root, count)) = saved.membership {
                    base = rows.base_diff(&transaction, MAX_DIRECT_PATCH, Some(&mut changes))?;
                    // Matching-key direct edits preserve topology. Use the sealed
                    // previous membership count rather than traversing its B-tree.
                    if count == rows.directories.len()
                        && base
                            .as_ref()
                            .is_some_and(|diff| diff.len() == changes.len())
                    {
                        baseline = Some((previous, saved, root));
                    }
                }
            }
        }
    }
    let (replacement_checksum, replacement_navigation) = replacement.unzip();
    let (checksum, previous_checksum) = match (replacement_checksum, baseline.as_ref()) {
        (Some(checksum), None) => (checksum, None),
        (_, baseline) => model.checksums(
            scope,
            generation,
            baseline.map(|(previous, _, _)| (previous.as_str(), changes.as_slice())),
        )?,
    };
    let seed = saved_seed.as_deref().unwrap_or(&checksum);
    let fast = baseline.and_then(|(_, saved, root)| {
        if previous_checksum.as_deref() != Some(saved.content.as_str()) {
            return None;
        }
        let reader = NavReader::new(scope, &saved, root);
        navigation_patches(&transaction, model, roots, &changes, &reader)
            .ok()
            .flatten()
            .map(|patches| (reader, patches))
    });
    let (wide_allocation, unchanged, root) = if let Some((
        NavReader { seal, membership },
        patches,
    )) = fast
    {
        write_direct_patch(&transaction, &seal, &changes, &patches)?;
        let root = membership.patch(&transaction, &seal, &patches)?;
        (seal.wide_allocation, changes.is_empty(), root)
    } else {
        let navigation = match replacement_navigation {
            Some(rows) => rows,
            None => model.navigation(roots)?,
        };
        let wide_allocation = navigation
            .iter()
            .any(|row| row.rollup.allocated > i64::MAX as u64);
        let seal = NavSeal::new(scope, seed, wide_allocation);
        let diffs = if comparable {
            let old_rows: usize = transaction.query_row("SELECT (SELECT count(*) FROM directories)+(SELECT count(*) FROM aliases)+(SELECT count(*) FROM exclusions)+(SELECT count(*) FROM nav_nodes NOT INDEXED)", [], |row| row.get(0)).map_err(|e| e.to_string())?;
            let budget = old_rows.max(rows.len() + navigation.len()) / 4;
            let base = match base {
                Some(diff) => Some(diff),
                None => rows.base_diff(&transaction, budget, None)?,
            };
            if let Some(base) = base.filter(|diff| diff.len() <= budget) {
                SaveRows::nav_diff(&transaction, &navigation, &seal, budget - base.len())?
                    .map(|navigation| Diffs { base, navigation })
            } else {
                None
            }
        } else {
            None
        };
        let unchanged = diffs
            .as_ref()
            .is_some_and(|diff| diff.base.len() + diff.navigation.len() == 0);
        match rows.write(
            &transaction,
            &navigation,
            &seal,
            diffs.as_ref(),
            needs_repair,
        ) {
            // A rare navigation ID collision or malformed existing index can require
            // recreating the table's indexes. No other write failure is masked.
            Err(error)
                if diffs.is_some() && error.contains("UNIQUE constraint failed: nav_nodes.") =>
            {
                rows.write(&transaction, &navigation, &seal, None, true)?
            }
            outcome => outcome?,
        }
        let root = navigation_proof::rebuild(&transaction, &seal, &navigation)?;
        (wide_allocation, unchanged, root)
    };
    let membership = navigation_proof::encode_root(&root, rows.directories.len());
    let header = header_seal(
        scope,
        generation,
        &checksum,
        seed,
        commit_cc,
        wide_allocation,
        &membership,
    );
    transaction.execute(
        "INSERT INTO metadata VALUES('scope',?1),('generation',?2),('checksum',?3),('nav_checksum',?4),('change_counter',?5),('nav_header',?6),('nav_wide',?7),(?8,?9)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE metadata.value<>excluded.value",
        params![scope, generation, checksum, seed, commit_cc.to_string(), header, if wide_allocation { "1" } else { "0" }, navigation_proof::ROOT_KEY, membership.as_slice()],
    ).map_err(|e| e.to_string())?;
    if version != STORE_VERSION {
        transaction
            .pragma_update(None, "user_version", STORE_VERSION)
            .map_err(|e| e.to_string())?;
    }
    if allocated_store_bytes(path) > budget {
        return Err("Compact transaction exceeds its allocated cache budget".into());
    }
    transaction.commit().map_err(|e| e.to_string())?;
    if needs_repair {
        if let Ok(mut paths) = NAVIGATION_REPAIRS.lock() {
            paths.retain(|previous| previous != path);
        }
    }
    Ok(unchanged)
}
fn allocated_store_bytes(path: &Path) -> u64 {
    [
        path.to_path_buf(),
        sqlite_companion(path, "-journal"),
        sqlite_companion(path, "-wal"),
        sqlite_companion(path, "-shm"),
    ]
    .iter()
    .filter_map(|path| fs::symlink_metadata(path).ok())
    .map(|meta| allocated(&meta))
    .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture {
        base: PathBuf,
        root: PathBuf,
        cache: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let base = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!(
                    "macdisk-audit-{}-{}-{}",
                    std::process::id(),
                    now_ms(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
            let root = base.join("scope");
            let cache = base.join("cache/inventory.index.sqlite");
            fs::create_dir_all(root.join("a")).unwrap();
            fs::create_dir_all(root.join("z")).unwrap();
            fs::create_dir_all(cache.parent().unwrap()).unwrap();
            Self { base, root, cache }
        }
        fn record(&self, recorder: &Recorder) {
            let mut pending = vec![self.root.clone()];
            while let Some(path) = pending.pop() {
                let meta = InventoryMeta::read(&path).unwrap();
                let mut layer = recorder.layer(&path, &meta);
                let mut frame = DirectoryFrame::open(&path, true).unwrap();
                while let Some(node) = frame.next() {
                    let node = node.unwrap();
                    let meta = frame.node_metadata(&node).unwrap();
                    if meta.directory {
                        pending.push(node.path);
                    } else {
                        layer.observe(&node.path, &meta);
                    }
                }
                recorder.merge(layer);
            }
        }
        fn begin(&self, reuse: bool) -> Session {
            Session::begin_audit(
                &self.cache,
                "audited-scope",
                std::slice::from_ref(&self.root),
                true,
                16 * MIB,
                reuse,
            )
            .unwrap()
        }
        fn run(&self) -> Arc<Run> {
            let run = super::super::tests::fixture_run(&self.root);
            let (bytes, files, directories) = self.oracle();
            {
                let mut snapshot = run.snapshot.lock().unwrap();
                snapshot.allocated_bytes = bytes;
                snapshot.logical_bytes = self.logical_oracle();
                snapshot.scanned_files = files;
                snapshot.scanned_directories = directories;
            }
            run
        }
        fn audit(&self, reuse: bool) -> Prepared {
            let mut session = self.begin(reuse);
            self.record(&session.recorder());
            let model = session.recorder.0.model.lock().unwrap().clone();
            let commit = session.finish_audit(&self.run()).unwrap().unwrap();
            let mut prepared = model
                .prepare(std::slice::from_ref(&self.root), commit.diagnostics)
                .unwrap();
            prepared.persistence_error = commit.persistence_error;
            prepared
        }
        fn model(&self) -> Model {
            let recorder = Recorder::new(64 * MIB as usize, HashSet::new());
            self.record(&recorder);
            let model = recorder.0.model.lock().unwrap().clone();
            model
        }
        fn logical_oracle(&self) -> u64 {
            let mut pending = vec![self.root.clone()];
            let mut seen = HashSet::new();
            let mut logical = 0;
            while let Some(path) = pending.pop() {
                let metadata = fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    pending.extend(
                        fs::read_dir(path)
                            .unwrap()
                            .map(|entry| entry.unwrap().path()),
                    );
                } else if metadata.nlink() <= 1 || seen.insert((metadata.dev(), metadata.ino())) {
                    logical += metadata.len();
                }
            }
            logical
        }
        fn oracle(&self) -> (u64, u64, u64) {
            let mut pending = vec![self.root.clone()];
            let mut identities = HashSet::new();
            let (mut bytes, mut files, mut dirs) = (0u64, 0u64, 0u64);
            while let Some(path) = pending.pop() {
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    dirs += 1;
                    bytes += allocated(&meta);
                    pending.extend(
                        fs::read_dir(path)
                            .unwrap()
                            .map(|entry| entry.unwrap().path()),
                    );
                } else {
                    files += 1;
                    if meta.nlink() <= 1 || identities.insert((meta.dev(), meta.ino())) {
                        bytes += allocated(&meta);
                    }
                }
            }
            (bytes, files, dirs)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }
    #[test]
    fn flat_files_use_only_directory_rows_and_bounded_hot_samples() {
        let fixture = Fixture::new();
        for index in 0..512 {
            fs::write(fixture.root.join(format!("file-{index}")), [0u8; 8]).unwrap();
        }
        let model = fixture.model();
        assert_eq!(model.directories.len(), 3);
        assert!(model.aliases.is_empty());
        let measured = fixture.audit(false);
        assert_eq!(measured.scanned_files, 512);
        assert_eq!(measured.scanned_directories, 3);
        assert_eq!(measured.allocated_bytes, fixture.oracle().0);
    }
    #[test]
    fn immediate_8k_file_changes_are_audited_without_event_waits() {
        let fixture = Fixture::new();
        for group in 0..32 {
            fs::create_dir_all(fixture.root.join(format!("group-{group}"))).unwrap();
        }
        for file in 0..8192 {
            fs::write(
                fixture
                    .root
                    .join(format!("group-{}/file-{file}", file % 32)),
                [0u8; 16],
            )
            .unwrap();
        }
        let baseline = fixture.audit(false);
        assert_eq!(baseline.scanned_files, 8192);
        for step in 0..9 {
            let target = fixture
                .root
                .join(format!("group-{}/file-{}", step % 32, step));
            fs::write(target, vec![1u8; (step + 3) * 8192]).unwrap();
            // No sleep/cookie/event flush: operations completed before native
            // enumeration must be represented by this audited endpoint.
            let measured = fixture.audit(true);
            let oracle = fixture.oracle();
            assert_eq!(
                (
                    measured.allocated_bytes,
                    measured.scanned_files,
                    measured.scanned_directories
                ),
                oracle,
                "immediate mutation step {step}"
            );
            assert_eq!(measured.diagnostics.metadata_entries, oracle.1 + oracle.2);
            assert_eq!(measured.diagnostics.metadata_entries, oracle.1 + oracle.2);
        }
    }
    #[test]
    fn closed_session_and_offline_changes_are_measured_from_metadata() {
        let fixture = Fixture::new();
        let path = fixture.root.join("a/data");
        fs::write(&path, [1u8; 8192]).unwrap();
        let before = fixture.audit(false);
        fs::write(&path, [2u8; 65536]).unwrap();
        fs::write(fixture.root.join("z/new"), [3u8; 12288]).unwrap();
        assert!(fixture.begin(true).has_baseline());
        let after = fixture.audit(true);
        assert!(after.allocated_bytes > before.allocated_bytes);
        assert_eq!(after.allocated_bytes, fixture.oracle().0);
        assert_eq!(after.scanned_files, 2);
        let connection = Connection::open(&fixture.cache).unwrap();
        let checkpoints: u64 = connection
            .query_row(
                "SELECT count(*) FROM metadata WHERE key='checkpoints'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            checkpoints, 0,
            "Freshness must not depend on event checkpoints"
        );
    }
    #[test]
    fn hardlink_ownership_is_lexical_and_external_writes_are_audited() {
        let fixture = Fixture::new();
        let a = fixture.root.join("a/canonical");
        let z = fixture.root.join("z/alias");
        let external = fixture.base.join("external");
        fs::write(&z, [1u8; 8192]).unwrap();
        fs::hard_link(&z, &a).unwrap();
        fs::hard_link(&z, &external).unwrap();
        let before = fixture.audit(false);
        fs::write(&external, [2u8; 65536]).unwrap();
        let after = fixture.audit(true);
        assert!(after.allocated_bytes > before.allocated_bytes);
        assert_eq!(after.allocated_bytes, fixture.oracle().0);
        assert_eq!(after.scanned_files, 2);
        assert_eq!(
            after.directories[&string(&fixture.root.join("z"))].allocated_bytes,
            InventoryMeta::read(&fixture.root.join("z"))
                .unwrap()
                .allocated
        );
    }
    #[test]
    fn newly_created_cross_boundary_hardlink_needs_no_event_identity_proof() {
        let fixture = Fixture::new();
        let a = fixture.root.join("a/original");
        fs::write(&a, [1u8; 8192]).unwrap();
        fixture.audit(false);
        fs::hard_link(&a, fixture.root.join("z/new-alias")).unwrap();
        let after = fixture.audit(true);
        assert_eq!(after.scanned_files, 2);
        assert_eq!(after.allocated_bytes, fixture.oracle().0);
    }
    #[test]
    fn formerly_linked_singleton_stays_in_the_durable_ledger() {
        let fixture = Fixture::new();
        let a = fixture.root.join("a/original");
        let z = fixture.root.join("z/alias");
        fs::write(&a, [1u8; 8192]).unwrap();
        fs::hard_link(&a, &z).unwrap();
        fixture.audit(false);
        fs::remove_file(z).unwrap();
        let after = fixture.audit(true);
        assert_eq!(after.scanned_files, 1);
        let model = load(&fixture.cache, "audited-scope", 64 * MIB as usize)
            .unwrap()
            .unwrap();
        assert_eq!(model.aliases.len(), 1);
        assert_eq!(model.aliases[&a].links, 1);
        assert_eq!(after.allocated_bytes, fixture.oracle().0);
    }
    #[test]
    fn dynamic_exclusion_does_not_hide_materialized_data_on_next_audit() {
        let fixture = Fixture::new();
        let path = fixture.root.join("a/placeholder");
        let mut session = fixture.begin(false);
        session
            .recorder()
            .exclude(&path, "cloud-excluded", "Formerly dataless");
        fixture.record(&session.recorder());
        let model = session.recorder.0.model.lock().unwrap().clone();
        session.finish_audit(&fixture.run()).unwrap().unwrap();
        assert!(
            !model
                .prepare(std::slice::from_ref(&fixture.root), Diagnostics::default())
                .unwrap()
                .coverage_complete
        );
        fs::write(path, [1u8; 8192]).unwrap();
        let after = fixture.audit(true);
        assert!(after.coverage_complete);
        assert_eq!(after.scanned_files, 1);
    }
    #[test]
    fn exclusions_mark_only_retained_ancestors_partial() {
        let fixture = Fixture::new();
        let mut model = fixture.model();
        model.exclusions.insert(
            fixture.root.join("a/excluded"),
            ("permission-excluded".into(), "Excluded fixture".into()),
        );
        let prepared = model
            .prepare(std::slice::from_ref(&fixture.root), Diagnostics::default())
            .unwrap();
        assert!(!prepared.coverage_complete);
        assert!(!prepared.directories[&string(&fixture.root)].complete);
        assert!(!prepared.directories[&string(&fixture.root.join("a"))].complete);
        assert!(prepared.directories[&string(&fixture.root.join("z"))].complete);
    }
    #[test]
    fn unmerged_duplicate_cancelled_and_overflowed_layers_cannot_commit() {
        let fixture = Fixture::new();
        let run = fixture.run();
        let mut session = fixture.begin(false);
        let meta = InventoryMeta::read(&fixture.root).unwrap();
        let layer = session.recorder().layer(&fixture.root, &meta);
        assert!(session.finish_audit(&run).unwrap().is_none());
        drop(layer);
        assert!(session.finish_audit(&run).unwrap().is_none());
        assert!(!fixture.cache.exists());
        let mut duplicate = fixture.begin(false);
        fixture.record(&duplicate.recorder());
        fixture.record(&duplicate.recorder());
        assert!(duplicate.finish_audit(&run).unwrap().is_none());
        let recorder = Recorder::new(1, HashSet::new());
        let layer = recorder.layer(&fixture.root, &meta);
        recorder.merge(layer);
        assert!(recorder.0.failed.load(Ordering::Relaxed));
        let mut cancelled = fixture.begin(false);
        fixture.record(&cancelled.recorder());
        run.cancelled.store(true, Ordering::Relaxed);
        assert!(cancelled.finish_audit(&run).unwrap().is_none());
    }
    #[test]
    fn durable_generation_survives_budget_rejection_and_corruption_recovers() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("a/data"), [1u8; 8192]).unwrap();
        fixture.audit(false);
        let model = load(&fixture.cache, "audited-scope", 64 * MIB as usize)
            .unwrap()
            .unwrap();
        let before = fs::read(&fixture.cache).unwrap();
        assert!(save(
            &fixture.cache,
            "replacement",
            &model,
            std::slice::from_ref(&fixture.root),
            "test-generation",
            1024,
            false
        )
        .is_err());
        assert_eq!(before, fs::read(&fixture.cache).unwrap());
        fs::write(&fixture.cache, b"corrupt SQLite").unwrap();
        let recovered = fixture.audit(true);
        assert!(recovered.persistence_error.is_none());
        assert!(fixture.begin(true).has_baseline());
    }
    #[test]
    fn loaded_aliases_cannot_escape_the_requested_scope() {
        let fixture = Fixture::new();
        let mut model = fixture.model();
        let outside = fixture.base.join("outside");
        fs::write(&outside, [1u8; 16]).unwrap();
        let mut meta = InventoryMeta::read(&outside).unwrap();
        meta.links = 2;
        model
            .aliases
            .insert(outside.clone(), File::new(&outside, &meta));
        assert!(model
            .validate_scope(std::slice::from_ref(&fixture.root), true)
            .is_err());
    }
    #[test]
    fn missing_accepted_file_layer_cannot_replace_a_committed_generation() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("a/accepted-file"), [1u8; 8192]).unwrap();
        fixture.audit(false);
        let before = fs::read(&fixture.cache).unwrap();
        let mut session = fixture.begin(true);
        let recorder = session.recorder();
        // Simulates a producer accepting a file outside any inventory frame.
        // The independent native oracle still counts that accepted node.
        for path in [
            &fixture.root,
            &fixture.root.join("a"),
            &fixture.root.join("z"),
        ] {
            recorder.merge(recorder.layer(path, &InventoryMeta::read(path).unwrap()));
        }
        assert!(session
            .finish_audit(&fixture.run())
            .unwrap_err()
            .contains("accepted by the native traversal"));
        assert_eq!(before, fs::read(&fixture.cache).unwrap());
    }
    #[test]
    fn unchanged_compact_rows_only_advance_the_generation_header() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("a/data"), [1u8; 8192]).unwrap();
        fixture.audit(false);
        let model = load(&fixture.cache, "audited-scope", 64 * MIB as usize)
            .unwrap()
            .unwrap();
        let connection = Connection::open(&fixture.cache).unwrap();
        for table in ["directories", "aliases", "exclusions", "nav_nodes"] {
            for operation in ["INSERT", "UPDATE", "DELETE"] {
                connection.execute_batch(&format!("CREATE TRIGGER forbid_{table}_{operation} BEFORE {operation} ON {table} BEGIN SELECT RAISE(ABORT,'unexpected data rewrite'); END;")).unwrap();
            }
        }
        drop(connection);
        let mut session = fixture.begin(true);
        fixture.record(&session.recorder());
        let run = fixture.run();
        run.snapshot.lock().unwrap().scan_id = "generation-2".into();
        let commit = session.finish_audit(&run).unwrap().unwrap();
        assert!(commit.persistence_error.is_none());
        assert_eq!(
            commit.diagnostics.reused_directories,
            model.directories.len() as u64
        );
        let connection = Connection::open(&fixture.cache).unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT value FROM metadata WHERE key='generation'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "generation-2"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name='hot'",
                    [],
                    |row| row.get::<_, u64>(0)
                )
                .unwrap(),
            0
        );
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_none());
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "generation-2",
            &fixture.root
        )
        .unwrap()
        .is_some());
    }
    #[test]
    fn version_five_layer_matches_legacy_at_sort_and_projection_caps() {
        let fixture = Fixture::new();
        let mut model = fixture.model();
        let direct = |bytes| Direct {
            device: 1,
            inode: 1,
            allocated: bytes,
            own_allocated: bytes,
            logical: 0,
            files: 0,
        };
        for directory in [
            "a-",
            "a-/dash",
            "a-/dash/child",
            "a/alpha",
            "a/alpha/grandchild",
            "a/alpha/grandchild/extra",
            "éclair",
        ] {
            model
                .directories
                .insert(fixture.root.join(directory), direct(1024));
        }
        for i in 0..(RESERVED_DIRECT_DIRECTORIES + 10) {
            let name = format!("d-{i:05}-{}", "s".repeat(if i % 7 == 0 { 100 } else { 12 }));
            model
                .directories
                .insert(fixture.root.join(name), direct((i % 11) as u64));
        }
        for i in 0..(MAX_SHALLOW_DIRECTORY_ROWS + 10) {
            let parent = fixture.root.join(if i % 3 == 0 { "a" } else { "z" });
            let child = parent.join(format!("child.{i:04}"));
            model
                .directories
                .insert(child.clone(), direct((10000 - i) as u64));
            model
                .directories
                .insert(child.join("deep"), direct((i % 97) as u64));
        }
        model.exclusions.insert(
            fixture.root.join("a/alpha/skipped"),
            ("permission-excluded".into(), "omitted in fixture".into()),
        );
        let roots = std::slice::from_ref(&fixture.root);
        save(
            &fixture.cache,
            "audited-scope",
            &model,
            roots,
            "generation",
            64 * MIB,
            false,
        )
        .unwrap();
        for requested in [
            &fixture.root,
            &fixture.root.join("a"),
            &fixture.root.join("a/alpha"),
            &fixture.root.join("a-/dash"),
        ] {
            let old = legacy_layer(model.clone(), roots, true, requested)
                .unwrap()
                .unwrap();
            let new = cached_layer(
                &fixture.cache,
                "audited-scope",
                roots,
                true,
                64 * MIB,
                "generation",
                requested,
            )
            .unwrap()
            .unwrap();
            assert_eq!(new.detail_complete, old.detail_complete);
            assert_eq!(
                serde_json::to_value(&new.summary).unwrap(),
                serde_json::to_value(&old.summary).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&new.entries).unwrap(),
                serde_json::to_value(&old.entries).unwrap()
            );
            assert_eq!(
                serde_json::to_value(&new.treemap_directories).unwrap(),
                serde_json::to_value(&old.treemap_directories).unwrap()
            );
        }
        let c = Connection::open(&fixture.cache).unwrap();
        assert_eq!(
            c.pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))
                .unwrap(),
            8192
        );
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM nav_nodes WHERE length(rollup)=49",
                [],
                |row| row.get::<_, usize>(0)
            )
            .unwrap(),
            model.directories.len()
        );
    }

    #[test]
    fn version_four_requires_full_verification_then_upgrades_on_audit() {
        let fixture = Fixture::new();
        fixture.audit(false);
        let roots = std::slice::from_ref(&fixture.root);
        let c = Connection::open(&fixture.cache).unwrap();
        c.execute_batch("DROP TABLE nav_nodes; DELETE FROM metadata WHERE key NOT IN ('scope','generation','checksum'); PRAGMA user_version=4;").unwrap();
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            roots,
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_some());
        c.execute(
            "UPDATE directories SET data=?1 WHERE path=?2",
            params![[0u8; 48], string(&fixture.root)],
        )
        .unwrap();
        drop(c);
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            roots,
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_none());
        assert!(fixture.audit(true).persistence_error.is_none());
        let c = Connection::open(&fixture.cache).unwrap();
        assert_eq!(
            c.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            STORE_VERSION
        );
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            roots,
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn original_v5_header_uses_verified_base_projection_until_audit_migrates_it() {
        let fixture = Fixture::new();
        let roots = std::slice::from_ref(&fixture.root);
        let model = fixture.model();
        let commit = |generation| {
            save(
                &fixture.cache,
                "audited-scope",
                &model,
                roots,
                generation,
                16 * MIB,
                false,
            )
            .unwrap()
        };
        assert!(!commit("fixture"));
        let mut connection = Connection::open(&fixture.cache).unwrap();
        let transaction = connection.transaction().unwrap();
        let cc = change_counter(&transaction, false).unwrap().wrapping_add(1);
        let checksum = metadata_value(&transaction, "checksum", 35)
            .unwrap()
            .unwrap();
        let seed = metadata_value(&transaction, "nav_checksum", 35)
            .unwrap()
            .unwrap();
        let header = legacy_header_seal("audited-scope", "fixture", &checksum, &seed, cc, false);
        transaction
            .execute_batch("DROP TABLE nav_membership; DROP INDEX idx_nav_lookup;")
            .unwrap();
        transaction
            .execute(
                "DELETE FROM metadata WHERE key=?1",
                [navigation_proof::ROOT_KEY],
            )
            .unwrap();
        transaction
            .execute(
                "UPDATE metadata SET value=?1 WHERE key='change_counter'",
                [cc.to_string()],
            )
            .unwrap();
        transaction
            .execute(
                "UPDATE metadata SET value=?1 WHERE key='nav_header'",
                [header],
            )
            .unwrap();
        transaction.commit().unwrap();
        let layer = |generation| {
            cached_layer(
                &fixture.cache,
                "audited-scope",
                roots,
                true,
                16 * MIB,
                generation,
                &fixture.root,
            )
            .unwrap()
        };
        // Indexed reads are unavailable, but the independently verified base
        // model can still serve the older published v5 cache.
        assert!(layer("fixture").is_some());
        assert!(navigation_proof::read_root(&connection).unwrap().is_none());
        commit("upgraded");
        assert!(navigation_proof::read_root(&connection).unwrap().is_some());
        assert!(valid_navigation_indexes(&connection).unwrap());
        assert!(layer("upgraded").is_some());
    }

    #[test]
    fn raw_rollup_corruption_fails_closed_without_a_sqlite_commit() {
        let fixture = Fixture::new();
        fixture.audit(false);
        let requested = fixture.root.join("a");
        let roots = std::slice::from_ref(&fixture.root);
        let c = Connection::open(&fixture.cache).unwrap();
        let cc = change_counter(&c, false).unwrap();
        let rollup: Vec<u8> = c
            .query_row("SELECT rollup FROM nav_nodes WHERE name='a'", [], |row| {
                row.get(0)
            })
            .unwrap();
        drop(c);
        let mut raw = fs::read(&fixture.cache).unwrap();
        let at = raw
            .windows(rollup.len())
            .position(|bytes| bytes == rollup)
            .unwrap();
        raw[at + 48] ^= 1;
        fs::write(&fixture.cache, raw).unwrap();
        assert_eq!(
            change_counter(&Connection::open(&fixture.cache).unwrap(), false).unwrap(),
            cc
        );
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            roots,
            true,
            16 * MIB,
            "fixture",
            &requested
        )
        .unwrap()
        .is_none());
        assert!(fixture.audit(true).persistence_error.is_none());
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            roots,
            true,
            16 * MIB,
            "fixture",
            &requested
        )
        .unwrap()
        .is_some());
    }

    fn sqlite_leaf_ranges(connection: &Connection, object: &str) -> Vec<std::ops::Range<usize>> {
        connection
            .prepare("SELECT pgoffset,pgsize FROM dbstat WHERE name=?1 AND pagetype='leaf' ORDER BY pgoffset")
            .unwrap()
            .query_map([object], |row| {
                let start: usize = row.get(0)?;
                Ok(start..start + row.get::<_, usize>(1)?)
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn unique_payload_offset(
        raw: &[u8],
        pages: &[std::ops::Range<usize>],
        payload: &[u8],
    ) -> usize {
        let mut offsets = pages.iter().flat_map(|page| {
            raw[page.clone()]
                .windows(payload.len())
                .enumerate()
                .filter(|(_, value)| *value == payload)
                .map(|(offset, _)| page.start + offset)
        });
        let offset = offsets
            .next()
            .expect("SQLite payload not on an expected leaf");
        assert_eq!(offsets.next(), None, "SQLite test payload must be unique");
        offset
    }

    #[test]
    fn flagged_repair_rebuilds_both_physically_corrupted_indexes_without_rewriting_rows() {
        let fixture = Fixture::new();
        let roots = std::slice::from_ref(&fixture.root);
        let model = fixture.model();
        let commit = |generation| {
            save(
                &fixture.cache,
                "audited-scope",
                &model,
                roots,
                generation,
                16 * MIB,
                false,
            )
            .unwrap()
        };
        assert!(!commit("initial"));
        let connection = Connection::open(&fixture.cache).unwrap();
        for op in ["INSERT", "UPDATE", "DELETE"] {
            connection.execute_batch(&format!("CREATE TRIGGER protect_nav_{op} BEFORE {op} ON nav_nodes BEGIN SELECT RAISE(ABORT,'unexpected navigation rewrite'); END;")).unwrap();
        }
        drop(connection);
        assert!(commit("original"));
        let connection = Connection::open(&fixture.cache).unwrap();
        let old_cc = change_counter(&connection, false).unwrap();
        let mut raw = fs::read(&fixture.cache).unwrap();
        let root = fixture.root.to_str().unwrap().as_bytes();
        for index in ["idx_nav_lookup", "idx_nav_parent"] {
            let offset = unique_payload_offset(&raw, &sqlite_leaf_ranges(&connection, index), root);
            // Damage index content without touching nav_nodes or sqlite_schema.
            raw[offset] = b'~';
        }
        drop(connection);
        fs::write(&fixture.cache, raw).unwrap();
        let connection = Connection::open(&fixture.cache).unwrap();
        assert!(valid_navigation_indexes(&connection).unwrap());
        assert_eq!(change_counter(&connection, false).unwrap(), old_cc);
        assert_ne!(
            connection
                .query_row("PRAGMA integrity_check(1)", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        drop(connection);
        let layer = |generation| {
            cached_layer(
                &fixture.cache,
                "audited-scope",
                roots,
                true,
                16 * MIB,
                generation,
                &fixture.root,
            )
            .unwrap()
        };
        assert!(layer("original").is_none());
        assert!(commit("repaired"));
        let connection = Connection::open(&fixture.cache).unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA integrity_check(1)", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        assert!(valid_navigation_indexes(&connection).unwrap());
        assert!(layer("repaired").is_some());
    }

    #[test]
    fn current_header_rejects_replayed_raw_nav_page_and_witnesses() {
        let fixture = Fixture::new();
        let roots = std::slice::from_ref(&fixture.root);
        let mut model = fixture.model();
        let empty = Direct {
            device: 1,
            inode: 1,
            allocated: 0,
            own_allocated: 0,
            logical: 0,
            files: 0,
        };
        for i in 0..1200 {
            model
                .directories
                .insert(fixture.root.join(format!("replay-{i:04}")), empty.clone());
        }
        let commit = |model: &Model, generation| {
            save(
                &fixture.cache,
                "audited-scope",
                model,
                roots,
                generation,
                16 * MIB,
                false,
            )
            .unwrap()
        };
        assert!(!commit(&model, "original"));
        let old = fs::read(&fixture.cache).unwrap();
        let connection = Connection::open(&fixture.cache).unwrap();
        let nav_pages = sqlite_leaf_ranges(&connection, "nav_nodes");
        assert!(nav_pages.len() > 2);
        let old_root: Vec<u8> = connection
            .query_row(
                "SELECT rollup FROM nav_nodes WHERE parent_id=0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let root_offset = unique_payload_offset(&old, &nav_pages, &old_root);
        let mut candidates = connection
            .prepare("SELECT id,name,rollup FROM nav_nodes WHERE name LIKE 'replay-%' ORDER BY id")
            .unwrap();
        let (id, name, old_rollup, old_page) = candidates
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .unwrap()
            .step_by(32)
            .find_map(|row| {
                let (id, name, rollup) = row.unwrap();
                let offset = unique_payload_offset(&old, &nav_pages, &rollup);
                let page = nav_pages
                    .iter()
                    .find(|page| page.contains(&offset))
                    .unwrap();
                (!page.contains(&root_offset)).then(|| (id, name, rollup, page.clone()))
            })
            .unwrap();
        drop(candidates);
        let keys = navigation_proof::witness_keys(id);
        let witness = |connection: &Connection, key| -> Vec<u8> {
            connection
                .query_row(
                    "SELECT data FROM nav_membership WHERE id=?1",
                    [key],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let old_witnesses = keys.map(|key| witness(&connection, key));
        drop(connection);

        let requested = fixture.root.join(name);
        model.directories.get_mut(&requested).unwrap().logical += 8192;
        // Allocation and topology do not change, so the old and new SQLite
        // pages have identical structure and the current lookup index is valid.
        assert!(!commit(&model, "current"));
        let mut current = fs::read(&fixture.cache).unwrap();
        let connection = Connection::open(&fixture.cache).unwrap();
        let cc = change_counter(&connection, false).unwrap();
        let current_rollup: Vec<u8> = connection
            .query_row("SELECT rollup FROM nav_nodes WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_ne!(current_rollup, old_rollup);
        assert!(old_page.contains(&unique_payload_offset(
            &current,
            &nav_pages,
            &current_rollup
        )));
        let proof_pages = sqlite_leaf_ranges(&connection, "nav_membership");
        let current_witnesses = keys.map(|key| witness(&connection, key));
        drop(connection);
        let layer = |generation| {
            cached_layer(
                &fixture.cache,
                "audited-scope",
                roots,
                true,
                16 * MIB,
                generation,
                &requested,
            )
            .unwrap()
        };
        assert_eq!(layer("current").unwrap().summary.logical_bytes, 8192);
        current[old_page.clone()].copy_from_slice(&old[old_page]);

        for (level, expected_error) in ["row membership", "membership leaf", "membership group"]
            .into_iter()
            .enumerate()
        {
            if level > 0 {
                let prior = &old_witnesses[level - 1];
                let fresh = &current_witnesses[level - 1];
                assert_eq!(prior.len(), fresh.len());
                assert_ne!(prior, fresh);
                let at = unique_payload_offset(&current, &proof_pages, fresh);
                current[at..at + fresh.len()].copy_from_slice(prior);
            }
            fs::write(&fixture.cache, &current).unwrap();
            let connection = Connection::open(&fixture.cache).unwrap();
            assert_eq!(change_counter(&connection, false).unwrap(), cc);
            assert_eq!(
                connection
                    .query_row("SELECT rollup FROM nav_nodes WHERE id=?1", [id], |row| row
                        .get::<_, Vec<
                        u8,
                    >>(
                        0
                    ))
                    .unwrap(),
                old_rollup
            );
            let saved = published_navigation_header(&connection, "audited-scope", "current")
                .unwrap()
                .unwrap();
            let reader = NavReader::new("audited-scope", &saved, saved.membership.unwrap().0);
            let error = indexed_layer(&connection, &reader, roots, &requested).unwrap_err();
            assert!(error.contains(expected_error), "{error}");
            assert!(layer("current").is_none());
        }

        assert!(!commit(&model, "repaired"));
        assert_eq!(layer("repaired").unwrap().summary.logical_bytes, 8192);
    }

    #[test]
    fn published_layer_rejects_journal_and_wal_companions() {
        let fixture = Fixture::new();
        fixture.audit(false);
        let roots = std::slice::from_ref(&fixture.root);
        let cached = || {
            cached_layer(
                &fixture.cache,
                "audited-scope",
                roots,
                true,
                16 * MIB,
                "fixture",
                &fixture.root,
            )
            .unwrap()
        };
        for suffix in ["-journal", "-wal", "-shm"] {
            let sidecar = sqlite_companion(&fixture.cache, suffix);
            fs::write(&sidecar, []).unwrap();
            assert!(cached().is_none());
            fs::remove_file(sidecar).unwrap();
        }
        assert!(cached().is_some());
    }

    #[test]
    fn integer_allocation_index_preserves_full_unsigned_order() {
        let fixture = Fixture::new();
        let mut model = fixture.model();
        let root = model.directories.get_mut(&fixture.root).unwrap();
        root.allocated = 0;
        root.own_allocated = 0;
        model
            .directories
            .get_mut(&fixture.root.join("a"))
            .unwrap()
            .allocated = i64::MAX as u64 + 100;
        model
            .directories
            .get_mut(&fixture.root.join("z"))
            .unwrap()
            .allocated = i64::MAX as u64 - 200;
        let roots = std::slice::from_ref(&fixture.root);
        save(
            &fixture.cache,
            "audited-scope",
            &model,
            roots,
            "fixture",
            16 * MIB,
            false,
        )
        .unwrap();
        let layer = cached_layer(
            &fixture.cache,
            "audited-scope",
            roots,
            true,
            16 * MIB,
            "fixture",
            &fixture.root,
        )
        .unwrap()
        .unwrap();
        assert_eq!(layer.entries[0].name, "a");
        assert_eq!(layer.entries[0].allocated_bytes, i64::MAX as u64 + 100);
        assert_eq!(layer.entries[1].name, "z");
        assert_eq!(layer.entries[1].allocated_bytes, i64::MAX as u64 - 200);
    }

    #[test]
    fn sqlite_change_counter_wraps_with_the_generation_commit() {
        let fixture = Fixture::new();
        fixture.audit(false);
        let mut bytes = fs::read(&fixture.cache).unwrap();
        // SQLite's version-valid-for field mirrors the file change counter.
        for offset in [24, 92] {
            bytes[offset..offset + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        }
        fs::write(&fixture.cache, bytes).unwrap();
        let audit = fixture.audit(true);
        assert!(audit.persistence_error.is_none());
        let c = Connection::open(&fixture.cache).unwrap();
        assert_eq!(change_counter(&c, false).unwrap(), 0);
        assert_eq!(
            metadata_value(&c, "change_counter", 10).unwrap().as_deref(),
            Some("0")
        );
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn paired_content_checksums_keep_v1_order_and_bytes() {
        let mut model = Model::default();
        let direct = |[device, inode, allocated, own_allocated, logical, files]: [u64; 6]| Direct {
            device,
            inode,
            allocated,
            own_allocated,
            logical,
            files,
        };
        let leaf = Path::new("/scan/a/leaf");
        let dash = Path::new("/scan/a-");
        model.directories.insert(
            leaf.into(),
            direct([1, 2, i64::MAX as u64 + 5, 4, u64::MAX, 6]),
        );
        model
            .directories
            .insert(dash.into(), direct([7, 8, 19, 10, 11, 12]));
        model
            .directories
            .insert("/scan/é".into(), direct([13, 14, 25, 16, 17, 18]));
        let alias = leaf.join("é");
        model.aliases.insert(
            alias.clone(),
            File {
                path: alias,
                device: 1,
                inode: 21,
                allocated: 22,
                logical: 23,
                links: 2,
            },
        );
        model.exclusions.insert(
            dash.join("hidden"),
            ("denied".into(), "line\nquoted \"é\"".into()),
        );

        // The edits are in SQLite BINARY order, the reverse of Path order.
        let changes = [
            DirectChange {
                path: dash,
                old: Direct {
                    files: 8,
                    ..model.directories[dash].clone()
                },
                fresh: &model.directories[dash],
            },
            DirectChange {
                path: leaf,
                old: Direct {
                    allocated: i64::MAX as u64 + 3,
                    ..model.directories[leaf].clone()
                },
                fresh: &model.directories[leaf],
            },
        ];
        let (fresh, old) = model
            .checksums("scope", "fresh", Some(("previous", &changes)))
            .unwrap();
        assert_eq!(fresh, "v1-8023e3662f8560d68dded9c319dd8295");
        assert_eq!(old.as_deref(), Some("v1-b9f58091af8feb22898afc27f8e995c9"));
        let (same_fresh, old) = model
            .checksums("scope", "fresh", Some(("previous", &[])))
            .unwrap();
        assert_eq!(same_fresh, fresh);
        assert_eq!(old.as_deref(), Some("v1-b7322a4691ffe4384130922067714beb"));
        assert_eq!(
            model
                .checksums("scope", "fresh", Some(("fresh", &[])))
                .unwrap(),
            (fresh.clone(), Some(fresh))
        );
    }

    #[test]
    fn bulk_rebuild_reinserts_rows_and_delta_preserves_update_triggers() {
        let fixture = Fixture::new();
        let roots = std::slice::from_ref(&fixture.root);
        let linked = fixture.root.join("a/link");
        fs::write(&linked, [1u8; 4096]).unwrap();
        fs::hard_link(linked, fixture.root.join("z/link")).unwrap();
        let mut model = fixture.model();
        assert_eq!(model.aliases.len(), 2);
        let excluded = fixture.root.join("a/hidden");
        model.exclusions.insert(
            excluded.clone(),
            ("permission-excluded".into(), "original".into()),
        );
        let commit = |model: &Model, generation| {
            assert!(!save(
                &fixture.cache,
                "audited-scope",
                model,
                roots,
                generation,
                16 * MIB,
                false
            )
            .unwrap());
        };
        commit(&model, "fresh");

        let c = Connection::open(&fixture.cache).unwrap();
        c.execute_batch("CREATE TABLE edit_log(table_name TEXT, operation TEXT);")
            .unwrap();
        for table in ["aliases", "directories", "exclusions", "nav_nodes"] {
            for op in ["INSERT", "UPDATE", "DELETE"] {
                c.execute_batch(&format!("CREATE TRIGGER watch_{table}_{op} AFTER {op} ON {table} BEGIN INSERT INTO edit_log VALUES('{table}','{op}'); END;")).unwrap();
            }
        }
        let edits = || {
            c.prepare("SELECT table_name,operation,count(*) FROM edit_log GROUP BY table_name,operation ORDER BY table_name,operation")
                .unwrap()
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, usize>(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        };
        model.exclusions.get_mut(&excluded).unwrap().1 = "changed".into();
        commit(&model, "delta");
        assert_eq!(edits(), [("exclusions".into(), "UPDATE".into(), 1)]);

        c.execute_batch("DELETE FROM edit_log; DROP INDEX idx_nav_lookup;")
            .unwrap();
        commit(&model, "bulk");
        let expected: Vec<(String, String, usize)> = [
            ("aliases", model.aliases.len()),
            ("directories", model.directories.len()),
            ("exclusions", model.exclusions.len()),
            ("nav_nodes", model.directories.len()),
        ]
        .into_iter()
        .flat_map(|(table, count)| ["DELETE", "INSERT"].map(|op| (table.into(), op.into(), count)))
        .collect();
        assert_eq!(edits(), expected);
        assert!(valid_navigation_indexes(&c).unwrap());
        assert_eq!(
            load(&fixture.cache, "audited-scope", 64 * MIB as usize)
                .unwrap()
                .unwrap()
                .exclusions,
            model.exclusions
        );
    }

    #[test]
    fn small_change_only_writes_changed_direct_and_ancestor_rows() {
        let fixture = Fixture::new();
        for directory in ["a/leaf", "a/leaf-sibling", "a-/sort-first", "éclair"] {
            fs::create_dir_all(fixture.root.join(directory)).unwrap();
        }
        for i in 0..32 {
            fs::create_dir(fixture.root.join(format!("z/other-{i}"))).unwrap();
        }
        let path = fixture.root.join("a/leaf/file");
        fs::write(&path, [1u8; 4096]).unwrap();
        assert!(fixture.audit(false).persistence_error.is_none());
        let c = Connection::open(&fixture.cache).unwrap();
        c.execute_batch("CREATE TABLE edits(table_name TEXT,operation TEXT);")
            .unwrap();
        for table in ["directories", "aliases", "exclusions", "nav_nodes"] {
            for op in ["INSERT", "UPDATE", "DELETE"] {
                c.execute_batch(&format!("CREATE TRIGGER observe_{table}_{op} AFTER {op} ON {table} BEGIN INSERT INTO edits VALUES('{table}','{op}'); END;")).unwrap();
            }
        }
        let old_cc = change_counter(&c, false).unwrap();
        drop(c);
        fs::write(&path, [2u8; 16384]).unwrap();
        let audit = fixture.audit(true);
        assert!(
            audit.persistence_error.is_none(),
            "{:?}",
            audit.persistence_error
        );
        let c = Connection::open(&fixture.cache).unwrap();
        let mut stmt = c.prepare("SELECT table_name,operation,count(*) FROM edits GROUP BY table_name,operation ORDER BY table_name").unwrap();
        let edits = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, usize>(2)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            edits,
            [
                ("directories".into(), "UPDATE".into(), 1),
                ("nav_nodes".into(), "UPDATE".into(), 3),
            ]
        );
        assert_eq!(change_counter(&c, false).unwrap(), old_cc.wrapping_add(1));
        assert_eq!(
            metadata_value(&c, "change_counter", 10).unwrap(),
            Some(old_cc.wrapping_add(1).to_string())
        );
    }

    #[test]
    fn verified_header_and_direct_patch_skip_full_navigation_and_match_full_audit() {
        let fixture = Fixture::new();
        let roots = std::slice::from_ref(&fixture.root);
        let a = fixture.root.join("a/leaf");
        let z = fixture.root.join("z/leaf");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&z).unwrap();
        fs::write(a.join("link"), [1u8; 4096]).unwrap();
        fs::hard_link(a.join("link"), z.join("link")).unwrap();
        let mut model = fixture.model();
        model.exclusions.insert(
            a.join("unreadable"),
            ("permission-excluded".into(), "Fixture exclusion".into()),
        );
        let direct = model.directories.get_mut(&z).unwrap();
        direct.allocated += 4096;
        direct.logical += 4096;
        direct.files += 1;
        let commit = |path: &Path, model: &Model, generation| {
            save(
                path,
                "audited-scope",
                model,
                roots,
                generation,
                16 * MIB,
                false,
            )
            .unwrap()
        };
        let check_work = |expected| assert_eq!(FULL_NAV_WORK.with(std::cell::Cell::take), expected);
        assert!(!commit(&fixture.cache, &model, "initial"));
        check_work((1, 0));
        assert!(commit(&fixture.cache, &model, "header-only"));
        check_work((0, 0));

        let reference = fixture.cache.with_extension("reference.sqlite");
        fs::copy(&fixture.cache, &reference).unwrap();
        let c = Connection::open(&fixture.cache).unwrap();
        c.execute_batch(
            "CREATE TABLE compact_edits(kind TEXT,name TEXT);
             CREATE TRIGGER direct_edit AFTER UPDATE ON directories
             BEGIN INSERT INTO compact_edits VALUES('direct',new.path); END;
             CREATE TRIGGER nav_edit AFTER UPDATE ON nav_nodes
             BEGIN INSERT INTO compact_edits VALUES('nav',new.name); END;
             CREATE TRIGGER proof_edit AFTER UPDATE ON nav_membership
             BEGIN INSERT INTO compact_edits VALUES('proof',new.id); END;
             CREATE TRIGGER proof_insert AFTER INSERT ON nav_membership
             BEGIN SELECT RAISE(ABORT,'unexpected proof insert'); END;
             CREATE TRIGGER proof_delete AFTER DELETE ON nav_membership
             BEGIN SELECT RAISE(ABORT,'unexpected proof delete'); END;",
        )
        .unwrap();
        for table in ["directories", "aliases", "exclusions", "nav_nodes"] {
            for op in ["INSERT", "DELETE"] {
                c.execute_batch(&format!("CREATE TRIGGER protect_{table}_{op} BEFORE {op} ON {table} BEGIN SELECT RAISE(ABORT,'unexpected rewrite'); END;")).unwrap();
            }
        }
        drop(c);
        // DDL itself advances SQLite's change counter. Publish a verified
        // header after installing the observers before measuring the fast path.
        assert!(commit(&fixture.cache, &model, "observed"));
        check_work((1, 1));
        assert!(commit(&fixture.cache, &model, "observed-header-only"));
        check_work((0, 0));
        assert_eq!(
            Connection::open(&fixture.cache)
                .unwrap()
                .query_row("SELECT count(*) FROM compact_edits", [], |row| row
                    .get::<_, u32>(0))
                .unwrap(),
            0
        );

        let direct = model.directories.get_mut(&a).unwrap();
        direct.allocated += 4096;
        direct.logical += 4096;
        direct.files += 1;
        let direct = model.directories.get_mut(&z).unwrap();
        direct.allocated -= 4096;
        direct.logical -= 4096;
        direct.files -= 1;
        assert!(!commit(&fixture.cache, &model, "patched"));
        check_work((0, 0));
        let c = Connection::open(&fixture.cache).unwrap();
        let mut q = c
            .prepare("SELECT kind,name FROM compact_edits WHERE kind<>'proof' ORDER BY kind,name")
            .unwrap();
        let edits = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        // The shared root is read but does not need writing when signed
        // sibling deltas cancel. The aliases and partial coverage are stable.
        assert_eq!(
            edits,
            [
                ("direct".into(), string(&a)),
                ("direct".into(), string(&z)),
                ("nav".into(), "a".into()),
                ("nav".into(), "leaf".into()),
                ("nav".into(), "leaf".into()),
                ("nav".into(), "z".into()),
            ]
        );
        let changed_keys = c
            .prepare(
                "SELECT name FROM compact_edits WHERE kind='proof' ORDER BY CAST(name AS INTEGER)",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|id| id.unwrap().parse::<usize>().unwrap())
            .collect::<Vec<_>>();
        let expected_keys = c
            .prepare("SELECT id FROM nav_nodes WHERE name IN ('a','z','leaf')")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .flat_map(|id| navigation_proof::witness_keys(id.unwrap()))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(changed_keys, expected_keys.into_iter().collect::<Vec<_>>());
        let r = Connection::open(&reference).unwrap();
        r.execute(
            "UPDATE metadata SET value='bad' WHERE key='change_counter'",
            [],
        )
        .unwrap();
        drop(r);
        assert!(!commit(&reference, &model, "patched"));
        // Even a tiny valid delta takes the full rebuild/compare path when the
        // prior counter is not sealed to this commit.
        check_work((1, 1));
        let nav_rows = |connection: &Connection| {
            let mut query = connection
                .prepare(
                    "SELECT id,parent_id,name,total_allocated,rollup FROM nav_nodes ORDER BY id",
                )
                .unwrap();
            query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Vec<u8>>(4)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            nav_rows(&c),
            nav_rows(&Connection::open(&reference).unwrap())
        );
        let layer = cached_layer(
            &fixture.cache,
            "audited-scope",
            roots,
            true,
            16 * MIB,
            "patched",
            &a,
        )
        .unwrap()
        .unwrap();
        assert!(!layer.summary.complete);
    }

    #[test]
    fn direct_patch_keeps_wide_order_or_falls_back_when_encoding_changes() {
        let fixture = Fixture::new();
        let roots = std::slice::from_ref(&fixture.root);
        let a = fixture.root.join("a");
        let mut model = fixture.model();
        for direct in model.directories.values_mut() {
            direct.own_allocated = 0;
            direct.allocated = 0;
        }
        let commit = |model: &mut Model, allocated, generation, expected_work, expected_wide| {
            model.directories.get_mut(&a).unwrap().allocated = allocated;
            assert!(!save(
                &fixture.cache,
                "audited-scope",
                model,
                roots,
                generation,
                16 * MIB,
                false,
            )
            .unwrap());
            assert_eq!(FULL_NAV_WORK.with(std::cell::Cell::take), expected_work);
            let c = Connection::open(&fixture.cache).unwrap();
            assert_eq!(
                metadata_value(&c, "nav_wide", 1).unwrap().as_deref(),
                Some(expected_wide)
            );
            let layer = cached_layer(
                &fixture.cache,
                "audited-scope",
                roots,
                true,
                16 * MIB,
                generation,
                &fixture.root,
            )
            .unwrap()
            .unwrap();
            assert_eq!(layer.entries[0].name, "a");
            assert_eq!(layer.entries[0].allocated_bytes, allocated);
        };
        let max = i64::MAX as u64;
        commit(&mut model, max - 1, "narrow", (1, 0), "0");
        commit(&mut model, max + 1, "became-wide", (1, 1), "1");
        commit(&mut model, max + 5, "still-wide", (0, 0), "1");
        commit(&mut model, max, "became-narrow", (1, 1), "0");
    }

    #[test]
    fn raw_direct_corruption_cannot_be_used_as_delta_baseline() {
        let fixture = Fixture::new();
        assert!(fixture.audit(false).persistence_error.is_none());
        let model = fixture.model();
        let direct = model.directories[&fixture.root.join("a")].encode_array();
        let mut raw = fs::read(&fixture.cache).unwrap();
        let offset = raw
            .windows(direct.len())
            .position(|row| row == direct)
            .unwrap();
        // This is still a decodable Direct, and no SQLite counter changes.
        raw[offset + 32] ^= 1;
        fs::write(&fixture.cache, raw).unwrap();
        FULL_NAV_WORK.with(std::cell::Cell::take);
        assert!(fixture.audit(true).persistence_error.is_none());
        assert_eq!(FULL_NAV_WORK.with(std::cell::Cell::take), (1, 1));
        assert_eq!(
            load(&fixture.cache, "audited-scope", 64 * MIB as usize)
                .unwrap()
                .unwrap()
                .directories,
            model.directories
        );
    }

    #[test]
    #[ignore = "release-only timings on isolated SQLite fixtures"]
    fn benchmark_indexed_layer_and_single_file_delta() {
        fn percentiles(times: &mut [f64]) -> (f64, f64) {
            times.sort_unstable_by(f64::total_cmp);
            (
                times[times.len() / 2],
                times[(times.len() * 95).div_ceil(100) - 1],
            )
        }
        for branches in [5, 50, 260] {
            let fixture = Fixture::new();
            let roots = std::slice::from_ref(&fixture.root);
            let budget = 64 * MIB;
            let mut model = fixture.model();
            let empty = Direct {
                device: 1,
                inode: 1,
                allocated: 0,
                own_allocated: 0,
                logical: 0,
                files: 0,
            };
            for i in 0..branches {
                let branch = fixture.root.join(format!("branch-{i:03}"));
                model.directories.insert(branch.clone(), empty.clone());
                for j in 0..40 {
                    let parent = branch.join(format!("directory-{j:03}"));
                    model.directories.insert(parent.clone(), empty.clone());
                    for k in 0..4 {
                        model
                            .directories
                            .insert(parent.join(format!("leaf-{k}")), empty.clone());
                    }
                }
            }
            let requested = fixture.root.join("branch-000/directory-000");
            let changed = requested.join("leaf-0");
            save(
                &fixture.cache,
                "audited-scope",
                &model,
                roots,
                "generation-0",
                budget,
                false,
            )
            .unwrap();
            let reference = fixture.cache.with_extension("full-compare.sqlite");
            fs::copy(&fixture.cache, &reference).unwrap();
            let mut delta_ms = [Vec::new(), Vec::new()];
            let mut unchanged_ms = [Vec::new(), Vec::new()];
            for i in 1..=15 {
                let leaf = model.directories.get_mut(&changed).unwrap();
                leaf.files = 1;
                leaf.allocated = i * 4096;
                leaf.logical = i * 4096;
                for mode in [(i % 2) as usize, (1 - i % 2) as usize] {
                    let path = [&fixture.cache, &reference][mode];
                    for expected_unchanged in [false, true] {
                        let generation = if expected_unchanged && i != 15 {
                            format!("generation-{i}-unchanged")
                        } else if expected_unchanged {
                            "generation-15".into()
                        } else {
                            format!("generation-{i}-delta")
                        };
                        if mode == 1 {
                            // Force the original full navigation verification
                            // without modifying the inventory, outside timing.
                            Connection::open(path)
                                .unwrap()
                                .execute(
                                    "UPDATE metadata SET value='bad' WHERE key='change_counter'",
                                    [],
                                )
                                .unwrap();
                        }
                        FULL_NAV_WORK.with(std::cell::Cell::take);
                        let started = std::time::Instant::now();
                        let unchanged = save(
                            path,
                            "audited-scope",
                            &model,
                            roots,
                            &generation,
                            budget,
                            false,
                        )
                        .unwrap();
                        let timings = if expected_unchanged {
                            &mut unchanged_ms
                        } else {
                            &mut delta_ms
                        };
                        timings[mode].push(started.elapsed().as_secs_f64() * 1000.0);
                        assert_eq!(unchanged, expected_unchanged);
                        assert_eq!(FULL_NAV_WORK.with(std::cell::Cell::take), (mode, mode));
                    }
                }
            }
            let mut cached_ms = Vec::new();
            for _ in 0..100 {
                let started = std::time::Instant::now();
                let layer = cached_layer(
                    &fixture.cache,
                    "audited-scope",
                    roots,
                    true,
                    budget,
                    "generation-15",
                    &requested,
                )
                .unwrap()
                .unwrap();
                cached_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(layer.summary.allocated_bytes, 15 * 4096);
                assert_eq!(layer.entries.len(), 4);
            }
            eprintln!(
                "sqlite v5 dirs={} median/p95 ms: delta fast={:?} full={:?}; unchanged fast={:?} full={:?}; cached={:?}",
                model.directories.len(),
                percentiles(&mut delta_ms[0]),
                percentiles(&mut delta_ms[1]),
                percentiles(&mut unchanged_ms[0]),
                percentiles(&mut unchanged_ms[1]),
                percentiles(&mut cached_ms)
            );
        }
    }
    #[test]
    fn cached_deep_layer_survives_deleted_filesystem_with_global_link_ownership() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.root.join("z/deep/grandchild")).unwrap();
        fs::create_dir_all(fixture.root.join("z/deep/grandchild/second/third/fourth")).unwrap();
        fs::write(
            fixture.root.join("z/deep/grandchild/second/third/payload"),
            [2u8; 4096],
        )
        .unwrap();
        fs::write(fixture.root.join("a/owner"), [1u8; 8192]).unwrap();
        fs::hard_link(
            fixture.root.join("a/owner"),
            fixture.root.join("z/deep/alias"),
        )
        .unwrap();
        let measured = fixture.audit(false);
        let requested = fixture.root.join("z/deep");
        let expected = measured.directories[&string(&requested)].allocated_bytes;
        fs::remove_dir_all(&fixture.root).unwrap();
        let layer = cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &requested,
        )
        .unwrap()
        .unwrap();
        assert_eq!(layer.summary.allocated_bytes, expected);
        assert!(layer.detail_complete);
        assert!(layer
            .entries
            .iter()
            .any(|row| row.path == string(&requested.join("grandchild"))));
        assert!(layer
            .treemap_directories
            .iter()
            .any(|row| row.path == string(&requested.join("grandchild/second/third"))));
        assert!(!layer
            .treemap_directories
            .iter()
            .any(|row| row.path.ends_with("fourth")));
        assert!(
            layer.summary.allocated_bytes < 8192,
            "Canonical allocation remains outside requested scope"
        );
    }
    #[test]
    fn cached_layers_fail_closed_on_scope_generation_eviction_and_counter_corruption() {
        let fixture = Fixture::new();
        fixture.audit(false);
        assert!(cached_layer(
            &fixture.cache,
            "wrong-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_none());
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "stale",
            &fixture.root
        )
        .unwrap()
        .is_none());
        let connection = Connection::open(&fixture.cache).unwrap();
        let mut data: Vec<u8> = connection
            .query_row(
                "SELECT data FROM directories WHERE path=?1",
                params![string(&fixture.root)],
                |row| row.get(0),
            )
            .unwrap();
        let mut direct = Direct::decode(&data).unwrap();
        direct.allocated += 4096;
        data = direct.encode_array().to_vec();
        connection
            .execute(
                "UPDATE directories SET data=?1 WHERE path=?2",
                params![data, string(&fixture.root)],
            )
            .unwrap();
        drop(connection);
        assert!(load(&fixture.cache, "audited-scope", 64 * MIB as usize)
            .unwrap_err()
            .contains("checksum"));
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_none());
        fs::remove_file(&fixture.cache).unwrap();
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_none());
    }
    #[test]
    fn byte_mismatch_cannot_commit_even_with_matching_file_and_directory_counts() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("a/file"), [1u8; 8192]).unwrap();
        fixture.audit(false);
        let before = fs::read(&fixture.cache).unwrap();
        let mut session = fixture.begin(true);
        fixture.record(&session.recorder());
        let run = fixture.run();
        run.snapshot.lock().unwrap().allocated_bytes += 4096;
        assert!(session
            .finish_audit(&run)
            .unwrap_err()
            .contains("bytes disagree"));
        assert_eq!(before, fs::read(&fixture.cache).unwrap());
    }

    #[test]
    fn cache_eviction_waits_until_the_sqlite_reader_closes() {
        use std::sync::mpsc;
        let fixture = Fixture::new();
        fixture.audit(false);
        let (opened_tx, opened_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        *READER_HOOK.get_or_init(|| Mutex::new(None)).lock().unwrap() = Some((
            fixture.cache.clone(),
            Box::new(move || {
                opened_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            }),
        ));
        let path = fixture.cache.clone();
        let root = fixture.root.clone();
        let reader = std::thread::spawn(move || {
            cached_layer(
                &path,
                "audited-scope",
                std::slice::from_ref(&root),
                true,
                16 * MIB,
                "fixture",
                &root,
            )
        });
        opened_rx.recv().unwrap();
        assert!(
            cache_storage_lock().0.try_lock().is_err(),
            "Open SQLite reader must own the physical-block accounting lock"
        );
        let path = fixture.cache.clone();
        let (evicting_tx, evicting_rx) = mpsc::channel();
        let evictor = std::thread::spawn(move || {
            evicting_tx.send(()).unwrap();
            let _storage = cache_storage_lock().lock().unwrap();
            fs::remove_file(path).unwrap();
        });
        evicting_rx.recv().unwrap();
        assert!(fixture.cache.exists());
        resume_tx.send(()).unwrap();
        assert!(reader.join().unwrap().unwrap().is_some());
        evictor.join().unwrap();
        assert!(!fixture.cache.exists());
    }
    #[test]
    fn header_probe_never_authorizes_corrupt_payload_or_header_only_reuse() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("a/file"), [1u8; 8192]).unwrap();
        fixture.audit(false);
        let connection = Connection::open(&fixture.cache).unwrap();
        connection
            .execute(
                "UPDATE directories SET data=?1 WHERE path=?2",
                params![vec![1u8, 2, 3], string(&fixture.root)],
            )
            .unwrap();
        drop(connection);
        // Compatible headers remain readable without decoding any old payload.
        // A full directory preload would reject this row before the native walk starts.
        assert!(probe_header(&fixture.cache, "audited-scope", 16 * MIB)
            .unwrap()
            .is_some());
        assert!(fixture.begin(true).has_baseline());
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_none());
        let audited = fixture.audit(true);
        assert_eq!(audited.allocated_bytes, fixture.oracle().0);
        assert!(audited.persistence_error.is_none());
        assert_eq!(audited.diagnostics.reused_directories, 0);
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn old_alias_hint_bytes_never_flow_into_a_fresh_singleton_measurement() {
        let fixture = Fixture::new();
        let original = fixture.root.join("a/original");
        let alias = fixture.root.join("z/alias");
        fs::write(&original, [1u8; 8192]).unwrap();
        fs::hard_link(&original, &alias).unwrap();
        fixture.audit(false);
        fs::remove_file(alias).unwrap();
        let connection = Connection::open(&fixture.cache).unwrap();
        let data: String = connection
            .query_row(
                "SELECT data FROM aliases WHERE path=?1",
                params![string(&original)],
                |row| row.get(0),
            )
            .unwrap();
        let mut old: File = serde_json::from_str(&data).unwrap();
        old.allocated += 1_000_000;
        old.logical += 2_000_000;
        connection
            .execute(
                "UPDATE aliases SET data=?1 WHERE path=?2",
                params![serde_json::to_string(&old).unwrap(), string(&original)],
            )
            .unwrap();
        drop(connection);
        assert!(
            fixture.begin(true).has_baseline(),
            "Bounded ID hints do not require loading old counters"
        );
        assert!(cached_layer(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            16 * MIB,
            "fixture",
            &fixture.root
        )
        .unwrap()
        .is_none());
        let measured = fixture.audit(true);
        assert_eq!(measured.allocated_bytes, fixture.oracle().0);
        assert_eq!(measured.logical_bytes, fixture.logical_oracle());
        let model = load(&fixture.cache, "audited-scope", 64 * MIB as usize)
            .unwrap()
            .unwrap();
        assert_eq!(model.aliases[&original].links, 1);
    }

    #[test]
    fn optional_hint_overflow_preserves_a_compatible_large_index() {
        let fixture = Fixture::new();
        let original = fixture.root.join("a/original");
        fs::write(&original, [1u8; 8192]).unwrap();
        let mut model = fixture.model();
        let mut meta = InventoryMeta::read(&original).unwrap();
        meta.links = (MAX_ALIAS_HINTS + 1) as u64;
        for index in 0..=MAX_ALIAS_HINTS {
            let path = fixture.root.join(format!("a/historical-alias-{index}"));
            model.aliases.insert(path.clone(), File::new(&path, &meta));
        }
        let direct = model.directories.get_mut(&fixture.root.join("a")).unwrap();
        direct.files = (MAX_ALIAS_HINTS + 1) as u64;
        direct.allocated = direct.own_allocated + meta.allocated * direct.files;
        direct.logical = meta.logical * direct.files;
        save(
            &fixture.cache,
            "audited-scope",
            &model,
            std::slice::from_ref(&fixture.root),
            "large-generation",
            64 * MIB,
            false,
        )
        .unwrap();
        drop(model);
        let before = fs::read(&fixture.cache).unwrap();
        let hints = probe_header(&fixture.cache, "audited-scope", 64 * MIB)
            .unwrap()
            .unwrap();
        assert_eq!(
            hints.len(),
            1,
            "Bounded duplicate identity hints remain useful"
        );
        let session = Session::begin_audit(
            &fixture.cache,
            "audited-scope",
            std::slice::from_ref(&fixture.root),
            true,
            64 * MIB,
            true,
        )
        .unwrap();
        assert!(session.has_baseline());
        assert!(
            !session.replace_store,
            "Optional hint truncation is not cache corruption"
        );
        assert_eq!(before, fs::read(&fixture.cache).unwrap());
    }
}
