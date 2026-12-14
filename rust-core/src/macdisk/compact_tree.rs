//! A directory is identified by its parent and a slice of the name arena.
//! Native workers own disjoint pre-order runs. Only the relatively few jobs
//! handed across queues require full paths during the final merge.
use super::*;
use std::ffi::OsStr;
mod codec;
mod patch;
mod watch;
pub(super) use watch::{enable_background_watcher, watch_status};

const ROOT: u32 = u32::MAX;
const SAMPLE_RESERVE: usize = MAX_LARGE_FILES * 4;

#[derive(Default, Clone, Copy)]
struct CompactDir {
    parent: u32,
    name_off: u32,
    name_len: u16,
    dev_idx: u16,
    ino: u64,
    // Multi-link charges are applied during rollup, never embedded in direct
    // bytes. This makes transfer to the next owner independent of scan order.
    direct_alloc: u64,
    direct_logical: u64,
    own_alloc: u64,
    direct_files: u32,
    rollup_alloc: u64,
    rollup_logical: u64,
    rollup_files: u32,
    rollup_dirs: u32,
    alive: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Alias {
    path: PathBuf,
    dev: u64,
    ino: u64,
    alloc: u64,
    logical: u64,
    links: u64,
    symlink: bool,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct TreeMeta {
    roots: Vec<PathBuf>,
    allow_protected: bool,
    index_policy_version: u32,
    volume_uuids: Vec<(u64, String)>,
    fsevent_id: u64,
    captured_at_ms: u64,
    scan_id: String,
    hardlink_aliases: Vec<Alias>,
    exclusions: Vec<DiskIssue>,
    top_large_files: Vec<DiskEntry>,
    // Best possible rank of a file omitted from the bounded reserve.
    sample_limit: Option<DiskEntry>,
}

#[derive(Clone, Default)]
pub(super) struct CompactTree {
    dirs: Vec<CompactDir>,
    name_arena: Vec<u8>,
    devices: Vec<u64>,
    meta: TreeMeta,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) recording: AtomicBool,
    shards: Mutex<Vec<Shard>>,
    issues: Mutex<Vec<DiskIssue>>,
    tree: Mutex<Option<Arc<CompactTree>>>,
    links: OnceLock<Links>,
    pub(super) unchanged_from: Mutex<Option<String>>,
    drained: Mutex<Option<String>>,
    pub(super) background: Option<String>,
    pub(super) inspection: bool,
}

#[derive(Default)]
pub(super) struct Shard {
    tree: CompactTree,
    starts: Vec<(usize, PathBuf)>,
    anchors: HashMap<u32, PathBuf>,
    failed: bool,
}
impl Shard {
    pub(super) fn anchor(&mut self, id: u32, path: &Path) {
        self.anchors.entry(id).or_insert_with(|| path.to_owned());
    }
    pub(super) fn begin(
        &mut self,
        path: &Path,
        meta: &InventoryMeta,
        parent: Option<u32>,
    ) -> Option<u32> {
        if parent.is_none() {
            self.starts.push((self.tree.dirs.len(), path.to_owned()));
        }
        let result = self.tree.add_dir(path, meta, parent.unwrap_or(ROOT));
        self.failed |= result.is_none();
        result
    }
    pub(super) fn file(&mut self, id: u32, parent: &Path, name: &OsStr, meta: &InventoryMeta) {
        self.tree.file(id, parent, name, meta);
    }
    pub(super) fn finish(&mut self, run: &Run) {
        run.compact
            .shards
            .lock()
            .unwrap()
            .push(std::mem::take(self));
    }
}

fn rank(a: &DiskEntry, b: &DiskEntry) -> std::cmp::Ordering {
    b.allocated_bytes
        .cmp(&a.allocated_bytes)
        .then_with(|| a.path.cmp(&b.path))
}
fn sample(rows: &mut Vec<DiskEntry>, parent: &Path, name: &OsStr, bytes: u64, logical: u64) {
    if rows.len() >= SAMPLE_RESERVE && rows.last().unwrap().allocated_bytes > bytes {
        return;
    }
    let path = parent.join(name);
    if rows.len() >= SAMPLE_RESERVE {
        let last = rows.last().unwrap();
        if bytes == last.allocated_bytes && path.as_path() >= Path::new(&last.path) {
            return;
        }
    }
    let mut row = new_entry(&path, false);
    row.allocated_bytes = bytes;
    row.logical_bytes = logical;
    row.file_count = 1;
    row.complete = true;
    let pos = rows.partition_point(|r| rank(r, &row).is_lt());
    rows.insert(pos, row);
    rows.truncate(SAMPLE_RESERVE);
}

impl CompactTree {
    fn device(&mut self, dev: u64) -> Option<u16> {
        if let Some(i) = self.devices.iter().position(|d| *d == dev) {
            return i.try_into().ok();
        }
        let idx = self.devices.len().try_into().ok()?;
        self.devices.push(dev);
        Some(idx)
    }
    fn add_dir(&mut self, path: &Path, meta: &InventoryMeta, parent: u32) -> Option<u32> {
        let name = if parent == ROOT {
            path.as_os_str()
        } else {
            path.file_name()?
        }
        .as_encoded_bytes();
        let id = u32::try_from(self.dirs.len()).ok().filter(|v| *v != ROOT)?;
        let dev_idx = self.device(meta.device)?;
        self.dirs.push(CompactDir {
            parent,
            name_off: self.name_arena.len().try_into().ok()?,
            name_len: name.len().try_into().ok()?,
            dev_idx,
            ino: meta.inode,
            direct_alloc: meta.allocated,
            own_alloc: meta.allocated,
            alive: true,
            ..Default::default()
        });
        self.name_arena.extend_from_slice(name);
        Some(id)
    }
    fn file(&mut self, id: u32, parent: &Path, name: &OsStr, meta: &InventoryMeta) {
        let d = &mut self.dirs[id as usize];
        d.direct_files += 1;
        if meta.links > 1 {
            self.meta.hardlink_aliases.push(Alias {
                path: parent.join(name),
                dev: meta.device,
                ino: meta.inode,
                alloc: meta.allocated,
                logical: meta.logical,
                links: meta.links,
                symlink: meta.symlink,
            });
        } else {
            d.direct_alloc += meta.allocated;
            d.direct_logical += meta.logical;
            if !meta.symlink {
                sample(
                    &mut self.meta.top_large_files,
                    parent,
                    name,
                    meta.allocated,
                    meta.logical,
                );
            }
        }
    }
    fn name(&self, id: u32) -> &OsStr {
        let d = self.dirs[id as usize];
        let start = d.name_off as usize;
        let bytes = &self.name_arena[start..start + d.name_len as usize];
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            OsStr::from_bytes(bytes)
        }
        #[cfg(not(unix))]
        {
            OsStr::new(std::str::from_utf8(bytes).unwrap_or_default())
        }
    }
    fn merge(run: &Run, meta: TreeMeta) -> Option<(Self, Links)> {
        let shards = std::mem::take(&mut *run.compact.shards.lock().ok()?);
        let mut tree = Self {
            meta,
            ..Default::default()
        };
        let mut segments = vec![];
        let mut devices = vec![];
        tree.dirs
            .reserve_exact(shards.iter().map(|s| s.tree.dirs.len()).sum());
        tree.name_arena
            .reserve_exact(shards.iter().map(|s| s.tree.name_arena.len()).sum());
        for (i, s) in shards.iter().enumerate() {
            if s.failed {
                return None;
            }
            devices.push(
                s.tree
                    .devices
                    .iter()
                    .map(|dev| tree.device(*dev))
                    .collect::<Option<Vec<_>>>()?,
            );
            for (j, (start, path)) in s.starts.iter().enumerate() {
                let end = s.starts.get(j + 1).map_or(s.tree.dirs.len(), |v| v.0);
                segments.push((path.components().count(), i, *start, end, path));
            }
        }
        // Merge root segments before the descendant work they delegated.
        segments.sort_unstable_by_key(|v| (!tree.meta.roots.contains(v.4), v.0));
        let mut anchors = HashMap::new();
        for (_, i, start, end, path) in segments {
            let shard = &shards[i];
            let base = tree.dirs.len();
            let parent = if tree.meta.roots.contains(path) {
                ROOT
            } else {
                *anchors.get(path.parent()?)?
            };
            for j in start..end {
                let mut d = shard.tree.dirs[j];
                let name = if j == start && parent != ROOT {
                    path.file_name()?
                } else {
                    shard.tree.name(j as u32)
                }
                .as_encoded_bytes();
                d.parent = if j == start {
                    parent
                } else {
                    (base + (d.parent as usize - start)).try_into().ok()?
                };
                d.dev_idx = devices[i][d.dev_idx as usize];
                d.name_off = tree.name_arena.len().try_into().ok()?;
                d.name_len = name.len().try_into().ok()?;
                tree.name_arena.extend_from_slice(name);
                let id = tree.dirs.len().try_into().ok()?;
                if j == start && parent == ROOT {
                    anchors.insert(path.as_path(), id);
                }
                if let Some(path) = shard.anchors.get(&(j as u32)) {
                    anchors.insert(path.as_path(), id);
                }
                tree.dirs.push(d);
            }
        }
        for mut s in shards {
            tree.meta
                .hardlink_aliases
                .append(&mut s.tree.meta.hardlink_aliases);
            tree.meta
                .top_large_files
                .append(&mut s.tree.meta.top_large_files);
        }
        tree.meta.top_large_files.sort_unstable_by(rank);
        tree.meta.top_large_files.truncate(SAMPLE_RESERVE);
        tree.meta.sample_limit = tree.meta.top_large_files.get(SAMPLE_RESERVE - 1).cloned();
        tree.meta.exclusions = std::mem::take(&mut *run.compact.issues.lock().ok()?);
        let links = Links::new(&tree);
        tree.rollup(&links, None)?;
        let totals = tree.totals();
        let s = run.snapshot.lock().ok()?;
        if (
            totals.allocated,
            totals.logical,
            totals.files,
            totals.directories,
        ) != (
            s.allocated_bytes,
            s.logical_bytes,
            s.scanned_files,
            s.scanned_directories,
        ) || links.roots.len() != tree.meta.roots.len()
        {
            return None;
        }
        Some((tree, links))
    }

    // The bounded CUBC detail index can fill in a different order on each
    // parallel scan. Select the same ranked three levels from CUBT on both
    // paths. Each parent ranks before its children (size, then path), so a
    // retained candidate always has its ancestor in the base or in the heap.
    fn projection(&self, links: &Links, s: &DiskScan) -> Vec<DiskEntry> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        type Candidate = (Reverse<u64>, PathBuf, u32);
        fn visit(
            tree: &CompactTree,
            links: &Links,
            base: &HashSet<&Path>,
            best: &mut BinaryHeap<Candidate>,
            parent: u32,
            path: &Path,
            depth: usize,
        ) {
            for id in links.children(parent) {
                let size = tree.dirs[id as usize].rollup_alloc;
                if size == 0
                    || (best.len() == MAX_TREEMAP_ROWS
                        && best
                            .peek()
                            .is_some_and(|(Reverse(floor), _, _)| size < *floor))
                {
                    continue;
                }
                let child = path.join(tree.name(id));
                if !base.contains(child.as_path()) {
                    best.push((Reverse(size), child.clone(), id));
                    if best.len() > MAX_TREEMAP_ROWS {
                        best.pop();
                    }
                }
                if depth < 3 {
                    visit(tree, links, base, best, id, &child, depth + 1);
                }
            }
        }
        let base = s.entries.iter().map(|e| Path::new(&e.path)).collect();
        let mut best = BinaryHeap::new();
        for &id in &links.roots {
            visit(
                self,
                links,
                &base,
                &mut best,
                id,
                Path::new(self.name(id)),
                1,
            );
        }
        let rows = best
            .into_iter()
            .map(|(_, path, id)| self.row(id, &path))
            .collect::<Vec<_>>();
        treemap_extra_rows(&s.roots, &s.entries, rows.iter())
    }
    fn totals(&self) -> Totals {
        let mut result = Totals::default();
        for d in self.dirs.iter().filter(|d| d.alive && d.parent == ROOT) {
            result.merge(d.totals(true));
        }
        result
    }
    fn rollup(&mut self, links: &Links, mut details: Option<&mut FileDetails>) -> Option<()> {
        for d in &mut self.dirs {
            d.rollup_alloc = d.direct_alloc;
            d.rollup_logical = d.direct_logical;
            d.rollup_files = d.direct_files;
            d.rollup_dirs = 1;
        }
        self.meta
            .hardlink_aliases
            .sort_unstable_by(|a, b| (a.dev, a.ino, &a.path).cmp(&(b.dev, b.ino, &b.path)));
        let mut prev = None;
        for a in &self.meta.hardlink_aliases {
            let key = (a.dev, a.ino);
            let owner = prev != Some(key);
            if let Some(row) = details
                .as_deref_mut()
                .and_then(|f| f.rows.get_mut(a.path.to_str()?))
            {
                *row = if owner { (a.alloc, a.logical) } else { (0, 0) };
            }
            if owner {
                let id = links.find(self, a.path.parent()?)?;
                let d = &mut self.dirs[id as usize];
                d.rollup_alloc = d.rollup_alloc.checked_add(a.alloc)?;
                d.rollup_logical = d.rollup_logical.checked_add(a.logical)?;
                prev = Some(key);
            }
        }
        for id in (0..self.dirs.len()).rev() {
            let d = self.dirs[id];
            if !d.alive || d.parent == ROOT {
                continue;
            }
            let parent = &mut self.dirs[d.parent as usize];
            if !parent.alive {
                return None;
            }
            parent.rollup_alloc = parent.rollup_alloc.checked_add(d.rollup_alloc)?;
            parent.rollup_logical = parent.rollup_logical.checked_add(d.rollup_logical)?;
            parent.rollup_files = parent.rollup_files.checked_add(d.rollup_files)?;
            parent.rollup_dirs = parent.rollup_dirs.checked_add(d.rollup_dirs)?;
        }
        Some(())
    }
    // Bound tombstones after repeated subtree replacements. Parent-before-
    // child order means the mapping is complete when each child is moved.
    fn compact_if_needed(&mut self) {
        let dead = self.dirs.iter().filter(|d| !d.alive).count();
        if dead == 0 || dead < self.dirs.len() / 8 {
            return;
        }
        let mut map = vec![ROOT; self.dirs.len()];
        let mut next = 0;
        let mut offset = 0;
        for i in 0..self.dirs.len() {
            let mut d = self.dirs[i];
            if !d.alive {
                continue;
            }
            map[i] = next as u32;
            if d.parent != ROOT {
                d.parent = map[d.parent as usize];
            }
            let start = d.name_off as usize;
            self.name_arena
                .copy_within(start..start + d.name_len as usize, offset);
            d.name_off = offset as u32;
            offset += d.name_len as usize;
            self.dirs[next] = d;
            next += 1;
        }
        self.dirs.truncate(next);
        self.name_arena.truncate(offset);
    }
    fn external_links_unchanged(&self) -> bool {
        // All aliases in a fully represented group are within the event
        // scope. Only groups with external names require an extra stat.
        self.meta
            .hardlink_aliases
            .chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino))
            .all(|group| {
                let a = &group[0];
                group.len() as u64 == a.links
                    || InventoryMeta::read_with_budget(&a.path, None).is_ok_and(|m| {
                        (m.device, m.inode, m.allocated, m.logical, m.links)
                            == (a.dev, a.ino, a.alloc, a.logical, a.links)
                            && !m.dataless
                    })
            })
    }
    fn samples(&self) -> Vec<DiskEntry> {
        let mut rows = self.meta.top_large_files.clone();
        let mut prev = None;
        for a in &self.meta.hardlink_aliases {
            if prev != Some((a.dev, a.ino)) && !a.symlink {
                sample(
                    &mut rows,
                    a.path.parent().unwrap(),
                    a.path.file_name().unwrap(),
                    a.alloc,
                    a.logical,
                );
            }
            prev = Some((a.dev, a.ino));
        }
        rows.truncate(MAX_LARGE_FILES);
        rows
    }
    fn row(&self, id: u32, path: &Path) -> DiskEntry {
        let complete = !self
            .meta
            .exclusions
            .iter()
            .any(|i| Path::new(&i.path).starts_with(path));
        self.dirs[id as usize]
            .totals(complete)
            .directory_entry(path)
    }
}
impl CompactDir {
    fn totals(&self, complete: bool) -> Totals {
        Totals {
            allocated: self.rollup_alloc,
            logical: self.rollup_logical,
            files: self.rollup_files.into(),
            directories: self.rollup_dirs.into(),
            complete,
        }
    }
}

// Two u32s per directory, only while patching or navigating. No absolute path
// strings or per-directory Vec allocations are needed for a multi-million tree.
struct Links {
    roots: Vec<u32>,
    first: Vec<u32>,
    next: Vec<u32>,
}
impl Links {
    fn new(tree: &CompactTree) -> Self {
        let mut links = Self {
            roots: vec![],
            first: vec![ROOT; tree.dirs.len()],
            next: vec![ROOT; tree.dirs.len()],
        };
        for (i, d) in tree.dirs.iter().enumerate() {
            if !d.alive {
                continue;
            }
            if d.parent == ROOT {
                links.roots.push(i as u32);
            } else {
                links.next[i] = std::mem::replace(&mut links.first[d.parent as usize], i as u32);
            }
        }
        links
    }
    fn children(&self, id: u32) -> impl Iterator<Item = u32> + '_ {
        std::iter::successors(Some(self.first[id as usize]), |i| {
            (*i != ROOT).then(|| self.next[*i as usize])
        })
        .take_while(|i| *i != ROOT)
    }
    fn find(&self, tree: &CompactTree, path: &Path) -> Option<u32> {
        let mut id = *self
            .roots
            .iter()
            .find(|id| path.starts_with(tree.name(**id)))?;
        for name in path.strip_prefix(tree.name(id)).ok()?.iter() {
            id = self
                .children(id)
                .find(|child| tree.dirs[*child as usize].alive && tree.name(*child) == name)?;
        }
        Some(id)
    }
}

pub(super) use watch::{fail_full, still_watching};

fn barrier_dir() -> Option<PathBuf> {
    let dir = cache_directory()?.join("events");
    fs::create_dir_all(&dir).ok()?;
    Some(dir)
}
fn volumes(roots: &[PathBuf]) -> Option<Vec<(u64, String)>> {
    let mut volumes = BTreeMap::new();
    for root in roots {
        let m = InventoryMeta::read_with_budget(root, None).ok()?;
        if !m.directory || m.symlink || m.dataless {
            return None;
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = volumes.entry(m.device) {
            slot.insert(fsevents::volume_uuid_for_dev(m.device)?);
        }
    }
    Some(volumes.into_iter().collect())
}
impl State {
    pub(super) fn new(background: Option<&str>, inspection: bool) -> Self {
        Self {
            background: background.map(str::to_owned),
            inspection,
            ..Default::default()
        }
    }
    pub(super) fn exclude(&self, path: &Path, kind: &str, message: &str) {
        if self.recording.load(Ordering::Relaxed) {
            self.issues.lock().unwrap().push(DiskIssue {
                path: string(path),
                kind: kind.into(),
                message: message.into(),
            });
        }
    }
    pub(super) fn persist(&self, path: &Path, budget: u64) {
        let tree_path = path.with_extension("tree.cubt");
        let guard = self.tree.lock().unwrap();
        let Some(tree) = guard.as_ref() else {
            return;
        };
        if let Some(previous) = self.unchanged_from.lock().unwrap().as_ref() {
            if CompactTree::advance_cursor(&tree.meta, &tree_path, previous).is_ok() {
                return;
            }
        }
        let Some(dir) = path.parent() else {
            return;
        };
        // save() writes a temporary sibling before rename. Both allocations
        // count against the same budget until publication completes.
        let Ok(files) = cache_files(dir, false) else {
            return;
        };
        let available = budget.saturating_sub(cache_allocated_bytes(&files) + 8192);
        if tree.save(&tree_path, available).is_err() {
            // This is a rebuildable companion. A stale generation must never
            // masquerade as the just-published snapshot.
            let _ = fs::remove_file(tree_path);
        }
    }
}
fn matches_scope(meta: &TreeMeta, roots: &[PathBuf], protected: bool, id: &str) -> bool {
    meta.roots == roots
        && meta.allow_protected == protected
        && meta.index_policy_version == INDEX_POLICY_VERSION
        && meta.scan_id == id
}
fn load_for(run: &Run) -> Option<Arc<CompactTree>> {
    if let Some(tree) = run.compact.tree.lock().ok()?.clone() {
        return Some(tree);
    }
    let s = run.snapshot.lock().ok()?.clone();
    if s.status != "complete"
        || s.index_policy_version != INDEX_POLICY_VERSION
        || s.freshness == "partial"
    {
        return None;
    }
    let roots = s.roots.iter().map(PathBuf::from).collect::<Vec<_>>();
    let path = cache_file(&cache_key(&roots, run.allow_protected))?.with_extension("tree.cubt");
    let _storage = cache_storage_lock().lock().ok()?;
    let tree = CompactTree::load(&path)?;
    if !matches_scope(&tree.meta, &roots, run.allow_protected, &s.scan_id) {
        return None;
    }
    let tree = Arc::new(tree);
    *run.compact.tree.lock().ok()? = Some(tree.clone());
    Some(tree)
}
pub(super) fn layer(run: &Run, parent: &Path) -> Option<DirectoryIndex> {
    let tree = load_for(run)?;
    let links = run.compact.links.get_or_init(|| Links::new(&tree));
    let id = links.find(&tree, parent)?;
    Some(
        links
            .children(id)
            .map(|id| {
                let row = tree.row(id, &parent.join(tree.name(id)));
                (row.path.clone(), row)
            })
            .collect(),
    )
}
pub(super) fn view(run: &Run, path: &Path) -> Option<Result<DiskScan, String>> {
    let tree = load_for(run)?;
    let links = run.compact.links.get_or_init(|| Links::new(&tree));
    let id = links.find(&tree, path)?;
    let mut rows = HashMap::new();
    let mut todo = vec![(id, path.to_path_buf(), 0)];
    while let Some((id, p, depth)) = todo.pop() {
        let row = tree.row(id, &p);
        rows.insert(row.path.clone(), row);
        if depth < 3 {
            todo.extend(
                links
                    .children(id)
                    .map(|child| (child, p.join(tree.name(child)), depth + 1)),
            );
        }
    }
    let s = run.snapshot.lock().ok()?;
    Some(snapshot_view_rows(&s, path, &rows.into(), false))
}
static REOPEN_REQUEST: AtomicUsize = AtomicUsize::new(0);
pub(super) fn published(run: &Run) {
    if !run.compact.inspection {
        REOPEN_REQUEST.fetch_add(1, Ordering::AcqRel);
    }
    let method = run.snapshot.lock().unwrap().scan_method.clone();
    if let Some(tree) = run.compact.tree.lock().unwrap().as_ref() {
        watch::install(run, tree, &method);
    }
}
pub(super) fn reopen(run: &Arc<Run>) {
    if !watch::enabled() {
        return;
    }
    let request = REOPEN_REQUEST.fetch_add(1, Ordering::AcqRel) + 1;
    let run = run.clone();
    let _ = std::thread::Builder::new()
        .name("mac-disk-reopen".into())
        .spawn(move || {
            if let Some(tree) = load_for(&run) {
                let reg = registry().lock().unwrap();
                if REOPEN_REQUEST.load(Ordering::Acquire) == request
                    && reg.active.is_none()
                    && reg.runs.contains_key(&tree.meta.scan_id)
                    && !reg.runs.values().any(|r| {
                        r.snapshot.lock().is_ok_and(|s| {
                            s.started_at_ms > tree.meta.captured_at_ms
                                && s.roots
                                    == tree
                                        .meta
                                        .roots
                                        .iter()
                                        .map(|p| string(p))
                                        .collect::<Vec<_>>()
                        })
                    })
                {
                    watch::install(&run, &tree, "cached");
                }
            }
        });
}
fn compatible(tree: &CompactTree, volumes: &[(u64, String)], now: u64) -> Result<(), String> {
    if tree.meta.volume_uuids != volumes || volumes.is_empty() {
        return Err("FSEvents volume UUID mismatch".into());
    }
    if tree.meta.fsevent_id == 0 || now == 0 || now < tree.meta.fsevent_id {
        return Err("FSEvents cursor unavailable or wrapped".into());
    }
    Ok(())
}
#[derive(Debug)]
enum RefreshError {
    Busy(String),
    Full(String),
}
impl From<&str> for RefreshError {
    fn from(reason: &str) -> Self {
        Self::Full(reason.into())
    }
}
fn previous_tree(path: &Path, previous: &str) -> Result<Arc<CompactTree>, RefreshError> {
    let resident = registry().lock().unwrap().runs.get(previous).cloned();
    // Keep the predecessor navigable even after its on-disk tree is replaced.
    if let Some(tree) = resident
        .as_ref()
        .and_then(|r| r.compact.tree.lock().ok()?.clone())
    {
        return Ok(tree);
    }
    let _storage = cache_storage_lock().lock().map_err(RefreshError::Busy)?;
    let tree = match resident {
        Some(run) => load_for(&run),
        None => CompactTree::load(&path.with_extension("tree.cubt")).map(Arc::new),
    };
    tree.ok_or_else(|| "No complete compact tree was retained".into())
}
fn refresh(run: &Run, roots: &[PathBuf], key: &str) -> Result<(), RefreshError> {
    let devices = volumes(roots).ok_or("FSEvents volume UUID unavailable")?;
    let path = cache_file(key).ok_or("No disk cache")?;
    let cache = {
        let _storage = cache_storage_lock().lock().map_err(RefreshError::Busy)?;
        read_reopened_cache_at(&path, key, false)
            .ok_or("No compatible saved scan")?
            .value
    };
    let previous = cache.snapshot.scan_id.clone();
    let tree = previous_tree(&path, &previous)?;
    if !matches_scope(&tree.meta, roots, run.allow_protected, &previous)
        || cache.snapshot.index_policy_version != INDEX_POLICY_VERSION
    {
        return Err("Compact tree generation or policy changed".into());
    }
    compatible(&tree, &devices, fsevents::current_event_id()).map_err(RefreshError::Full)?;
    // A replacement at the same pathname while the process was stopped
    // predates WatchRoot. Compare the stored root identities explicitly.
    // A worker may finish a whole branch inside the first root segment
    // before the next root is merged. Root rows need not be contiguous.
    let mut pending_roots: HashSet<_> = roots.iter().map(PathBuf::as_path).collect();
    for (id, d) in tree
        .dirs
        .iter()
        .enumerate()
        .filter(|(_, d)| d.parent == ROOT)
    {
        let path = Path::new(tree.name(id as u32));
        if !d.alive || !pending_roots.remove(path) {
            return Err("Unexpected compact root identity".into());
        }
        let m =
            InventoryMeta::read_with_budget(path, None).map_err(|_| "FSEvents root unavailable")?;
        if m.inode != d.ino
            || m.device != tree.devices[d.dev_idx as usize]
            || !m.directory
            || m.dataless
        {
            return Err("FSEvents root identity changed".into());
        }
        if pending_roots.is_empty() {
            break;
        }
    }
    if !pending_roots.is_empty() {
        return Err("Missing compact root identity".into());
    }
    let timeout = Duration::from_secs(5);
    let result = if let Some(w) = watch::watcher(&previous) {
        *run.compact.drained.lock().unwrap() = Some(previous.clone());
        w.drain_with_barrier(timeout)
    } else {
        fsevents::catch_up_since(
            roots,
            tree.meta.fsevent_id,
            barrier_dir().as_deref(),
            timeout,
        )
    };
    let delta = match result {
        fsevents::CatchUpResult::FallbackFull { reason } => return Err(RefreshError::Full(reason)),
        fsevents::CatchUpResult::Delta(d) => d,
    };
    if volumes(roots).as_deref() != Some(&devices) || delta.latest_event_id < tree.meta.fsevent_id {
        return Err("FSEvents volume or cursor changed during catch-up".into());
    }
    apply_delta(run, Arc::unwrap_or_clone(tree), cache, delta)
}
fn apply_delta(
    run: &Run,
    mut tree: CompactTree,
    cache: Cache,
    delta: fsevents::Delta,
) -> Result<(), RefreshError> {
    let previous = cache.snapshot.scan_id.clone();
    let unchanged = delta.dirty_dirs.is_empty()
        && delta.dirty_subtrees.is_empty()
        && tree.external_links_unchanged();
    let mut cache = if unchanged {
        *run.compact.unchanged_from.lock().unwrap() = Some(previous);
        cache
    } else {
        let path = cache_file(&cache.key).ok_or("No disk cache")?;
        let cache = {
            let _storage = cache_storage_lock().lock().map_err(RefreshError::Busy)?;
            read_cache_at(&path, &cache.key, false)
                .filter(|c| c.snapshot.scan_id == previous)
                .ok_or("Saved generation changed")?
        };
        tree.patch(run, &delta, cache)
            .ok_or("Directory changes require a full metadata audit")?
    };
    if run.cancelled.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    let s = &mut cache.snapshot;
    if unchanged && s.treemap_entries.is_empty() && !cache.index.is_empty() {
        s.treemap_entries = tree.projection(&Links::new(&tree), s);
    }
    let mut snapshot = run.snapshot.lock().unwrap();
    s.scan_id = snapshot.scan_id.clone();
    s.started_at_ms = snapshot.started_at_ms;
    s.updated_at_ms = now_ms();
    s.elapsed_ms = s.updated_at_ms.saturating_sub(s.started_at_ms);
    s.scan_method = "incremental".into();
    s.freshness = "verified".into();
    s.fallback_reason = None;
    s.history_save_failed = false;
    s.cache_age_ms = 0;
    s.cache_hit = false;
    tree.meta.scan_id = s.scan_id.clone();
    tree.meta.captured_at_ms = s.updated_at_ms;
    tree.meta.fsevent_id = delta.latest_event_id;
    *run.compact.tree.lock().unwrap() = Some(Arc::new(tree));
    *run.index.lock().unwrap() = cache.index.into();
    run.index_complete
        .store(cache.index_complete, Ordering::Relaxed);
    *run.file_details.lock().unwrap() = cache.file_details;
    *snapshot = cache.snapshot;
    Ok(())
}

pub(super) fn scan(
    run: Arc<Run>,
    roots: Vec<PathBuf>,
    workers: usize,
    key: &str,
    force_full: bool,
) {
    if !force_full {
        match refresh(&run, &roots, key) {
            Ok(()) => return,
            Err(RefreshError::Busy(reason)) => {
                run.snapshot.lock().unwrap().fallback_reason = Some(reason)
            }
            Err(RefreshError::Full(reason)) => {
                // Busy admission and lease failures never reach reconciliation.
                // Once a delta cannot prove a complete result, only a manual
                // audit can safely establish a new baseline for this watcher.
                if let Some(id) = &run.compact.background {
                    if !run.cancelled.load(Ordering::Relaxed) {
                        watch::fail_full(id, reason.clone());
                    }
                }
                run.snapshot.lock().unwrap().fallback_reason = Some(reason);
            }
        }
    }
    if run.compact.background.is_some() || run.cancelled.load(Ordering::Relaxed) {
        let mut s = run.snapshot.lock().unwrap();
        s.status = "cancelled".into();
        s.freshness = "partial".into();
        return;
    }
    let meta = TreeMeta {
        fsevent_id: fsevents::current_event_id(),
        volume_uuids: volumes(&roots).unwrap_or_default(),
        roots: roots.clone(),
        allow_protected: run.allow_protected,
        index_policy_version: INDEX_POLICY_VERSION,
        scan_id: run.snapshot.lock().unwrap().scan_id.clone(),
        ..Default::default()
    };
    run.compact.recording.store(true, Ordering::Relaxed);
    let traversed = scan_roots_with_workers(run.clone(), roots, workers);
    run.compact.recording.store(false, Ordering::Relaxed);
    if !traversed {
        return;
    }
    let good =
        !run.cancelled.load(Ordering::Relaxed) && !run.measurement_gap.load(Ordering::Relaxed);
    let tree = good.then(|| CompactTree::merge(&run, meta)).flatten();
    run.compact.shards.lock().unwrap().clear();
    let mut s = run.snapshot.lock().unwrap();
    if let Some((mut tree, links)) = tree {
        tree.meta.captured_at_ms = now_ms();
        s.entries.retain(|r| r.kind != "file");
        s.entries.extend(tree.samples());
        s.entries.sort_unstable_by(rank);
        s.treemap_entries = tree.projection(&links, &s);
        *run.compact.tree.lock().unwrap() = Some(Arc::new(tree));
    } else if good {
        s.fallback_reason = Some("Compact tree did not match measured totals".into());
    }
    s.status = if run.cancelled.load(Ordering::Relaxed) {
        "cancelled"
    } else {
        "complete"
    }
    .into();
    s.coverage_complete &= s.status == "complete";
    s.freshness = if good && s.status == "complete" {
        "verified"
    } else {
        "partial"
    }
    .into();
    s.scan_method = "full".into();
    s.updated_at_ms = now_ms();
    s.elapsed_ms = s.updated_at_ms.saturating_sub(s.started_at_ms);
    s.current_path.clear();
    if s.status != "complete" {
        s.treemap_entries.clear();
    } else if run.compact.tree.lock().unwrap().is_none() {
        s.treemap_entries = treemap_projection(&s, &run.index.lock().unwrap(), &s.entries);
    }
}

#[cfg(test)]
mod tests;
