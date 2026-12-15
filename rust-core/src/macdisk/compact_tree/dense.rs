//! Per-name accounting is optional. Directory totals in CUBT remain authoritative.
use super::*;
use std::ffi::OsString;
mod disk;

pub(in crate::macdisk) const MIN_FILES: u32 = 1_024;
pub(in crate::macdisk) const MAX_FILES: usize = 600_000;
type Key = (u64, u64);
type Sizes = (u64, u64);

#[derive(Clone)]
pub(in crate::macdisk) struct DenseDir {
    pub(in crate::macdisk) dev: u64,
    pub(in crate::macdisk) ino: u64,
    pub(in crate::macdisk) direct_files: u32,
    pub(in crate::macdisk) direct_alloc: u64,
    pub(in crate::macdisk) direct_logical: u64,
    pub(in crate::macdisk) own_alloc: u64,
    pub(in crate::macdisk) entries: HashMap<Box<[u8]>, Sizes>,
    pub(super) spellings: Spellings,
}

// A case-insensitive APFS lookup can succeed even when the supplied byte
// spelling never appeared in the ledger. The ordinary lowercase cache names
// need no second copy. Never infer Unicode normalization from Rust casing.
#[derive(Clone, Default)]
pub(super) struct Spellings {
    mixed: HashMap<Vec<u8>, u32>,
    unicode: u32,
}

impl Spellings {
    pub(super) fn add(&mut self, name: &[u8]) {
        if !name.is_ascii() {
            self.unicode += 1;
        } else if name.iter().any(u8::is_ascii_uppercase) {
            *self.mixed.entry(name.to_ascii_lowercase()).or_default() += 1;
        }
    }

    fn remove(&mut self, name: &[u8]) {
        if !name.is_ascii() {
            self.unicode -= 1;
        } else if name.iter().any(u8::is_ascii_uppercase) {
            let lower = name.to_ascii_lowercase();
            let count = self.mixed.get_mut(&lower).unwrap();
            *count -= 1;
            if *count == 0 {
                self.mixed.remove(&lower);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    files: u32,
    alloc: u64,
    logical: u64,
    own: u64,
}

impl From<CompactDir> for Stamp {
    fn from(d: CompactDir) -> Self {
        Self {
            files: d.direct_files,
            alloc: d.direct_alloc,
            logical: d.direct_logical,
            own: d.own_alloc,
        }
    }
}

impl DenseDir {
    fn ambiguous_spelling(&self, name: &[u8]) -> bool {
        if self.spellings.unicode > 0 || !name.is_ascii() {
            return true;
        }
        if name.iter().any(u8::is_ascii_uppercase) {
            let lower = name.to_ascii_lowercase();
            self.entries.contains_key(lower.as_slice()) || self.spellings.mixed.contains_key(&lower)
        } else {
            self.spellings.mixed.contains_key(name)
        }
    }

    fn stamp(&self) -> Stamp {
        Stamp {
            files: self.direct_files,
            alloc: self.direct_alloc,
            logical: self.direct_logical,
            own: self.own_alloc,
        }
    }

    fn verified(&self, key: Key, expected: Stamp) -> bool {
        (self.dev, self.ino) == key
            && self.stamp() == expected
            && self.entries.len() == expected.files as usize
            && self
                .entries
                .values()
                .try_fold((expected.own, 0u64), |(a, l), &(bytes, len)| {
                    Some((a.checked_add(bytes)?, l.checked_add(len)?))
                })
                == Some((expected.alloc, expected.logical))
    }
}

#[derive(Clone)]
enum Entry {
    Ready(Arc<DenseDir>),
    Lazy(Stamp),
}
impl Entry {
    fn stamp(&self) -> Stamp {
        match self {
            Self::Ready(dir) => dir.stamp(),
            Self::Lazy(stamp) => *stamp,
        }
    }
}

#[derive(Default)]
pub(in crate::macdisk) struct DenseDirLedger {
    dirs: BTreeMap<Key, Entry>,
    files: usize,
    #[cfg(test)]
    pub(super) cap_for_test: Option<usize>,
    source: Mutex<Option<disk::Binding>>,
}
impl Clone for DenseDirLedger {
    fn clone(&self) -> Self {
        Self {
            dirs: self.dirs.clone(),
            files: self.files,
            #[cfg(test)]
            cap_for_test: self.cap_for_test,
            source: Mutex::new(self.source.lock().unwrap().clone()),
        }
    }
}

impl DenseDirLedger {
    fn invalidate(&mut self, key: Key) {
        if let Some(source) = self.source.get_mut().unwrap() {
            source.clean.remove(&key);
        }
    }

    pub(super) fn remove(&mut self, key: Key) {
        if let Some(old) = self.dirs.remove(&key) {
            self.invalidate(key);
            self.files -= old.stamp().files as usize;
        }
    }

    pub(super) fn merge_captures(&mut self, captured: Self) {
        for (key, entry) in captured.dirs {
            self.put(key, entry);
        }
    }

    fn put(&mut self, key: Key, entry: Entry) {
        self.remove(key);
        let count = entry.stamp().files as usize;
        if !(MIN_FILES as usize..=MAX_FILES).contains(&count) {
            return;
        }
        self.files += count;
        self.dirs.insert(key, entry);
        self.trim();
    }

    fn trim(&mut self) {
        #[cfg(test)]
        let cap = self.cap_for_test.unwrap_or(MAX_FILES);
        #[cfg(not(test))]
        let cap = MAX_FILES;
        while self.files > cap {
            let smallest = *self
                .dirs
                .iter()
                .min_by_key(|(_, e)| e.stamp().files)
                .unwrap()
                .0;
            self.remove(smallest);
        }
    }

    pub(in crate::macdisk) fn insert(&mut self, dir: DenseDir) {
        let key = (dir.dev, dir.ino);
        if dir.verified(key, dir.stamp()) {
            self.put(key, Entry::Ready(Arc::new(dir)));
        } else {
            self.remove(key);
        }
    }

    fn get_verified(&mut self, key: Key, stamp: Stamp) -> Option<&mut DenseDir> {
        let entry = self.dirs.get_mut(&key)?;
        if entry.stamp() != stamp {
            return None;
        }
        if let Entry::Lazy(_) = entry {
            let source = self.source.get_mut().ok()?.as_ref()?;
            *entry = Entry::Ready(Arc::new(source.load(key, stamp)?));
        }
        let Entry::Ready(dir) = entry else {
            return None;
        };
        // Sums were checked on admission or decode. Checked arithmetic on each
        // mutation preserves that proof without walking every name again.
        if (dir.dev, dir.ino) != key || dir.entries.len() != stamp.files as usize {
            return None;
        }
        Some(Arc::make_mut(dir))
    }
}

fn valid_name(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes != b"."
        && bytes != b".."
        && !bytes.contains(&b'/')
        && !bytes.contains(&0)
}

// A lookup via the *old* spelling of a case-only rename still succeeds
// on case-insensitive APFS. Ask for the actual leaf name, including for a
// symlink, before accepting any surviving entry into the byte-keyed ledger.
#[cfg(target_os = "macos")]
pub(super) fn matches_leaf_name(path: &Path, expected: &OsStr) -> Option<bool> {
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut c_path = [0u8; libc::PATH_MAX as usize];
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.len() >= c_path.len() || bytes.contains(&0) {
        return None;
    }
    c_path[..bytes.len()].copy_from_slice(bytes);
    // Darwin returns the packed record length, then an attrreference_t
    // whose signed offset is relative to the start of the reference.
    let mut record = [0u8; 12 + libc::PATH_MAX as usize];
    // SAFETY: c_path is NUL-terminated. The initialized input and writable
    // output buffers remain valid for this synchronous metadata query.
    let result = unsafe {
        libc::getattrlist(
            c_path.as_ptr().cast(),
            std::ptr::addr_of_mut!(request).cast(),
            record.as_mut_ptr().cast(),
            record.len(),
            libc::FSOPT_NOFOLLOW,
        )
    };
    if result != 0 {
        return None;
    }
    let length = u32::from_ne_bytes(record[..4].try_into().unwrap()) as usize;
    let offset = i32::from_ne_bytes(record[4..8].try_into().unwrap());
    let size = u32::from_ne_bytes(record[8..12].try_into().unwrap()) as usize;
    if offset < 8 || length > record.len() {
        return None;
    }
    let start = 4 + offset as usize;
    let actual = record[..length]
        .get(start..start + size)?
        .strip_suffix(&[0])?;
    Some(actual == expected.as_encoded_bytes())
}

fn stat_names(
    run: &Run,
    parent: &Path,
    names: &BTreeSet<OsString>,
    budget: &Arc<ScanBudget>,
    dev: u64,
    limit: u64,
) -> Option<Vec<Option<Sizes>>> {
    let names: Vec<_> = names.iter().collect();
    let check = |name: &&OsString| {
        if !valid_name(name.as_encoded_bytes()) || run.cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let path = parent.join(name);
        if scope_excluded(run, &path) || excluded(&path) || internal_cache_path(&path) {
            return None;
        }
        match InventoryMeta::read_with_budget(&path, Some(budget)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
            Ok(m)
                if !m.directory
                    && !m.dataless
                    && m.links == 1
                    && !different_device(&m, dev)
                    && m.device == dev
                    && m.allocated < limit =>
            {
                #[cfg(target_os = "macos")]
                if !matches_leaf_name(&path, name)? {
                    return None;
                }
                Some(Some((m.inode, (m.allocated, m.logical))))
            }
            _ => None,
        }
    };
    let stats: Vec<_> = if names.len() <= 16 || budget.workers() == 1 {
        names.iter().map(check).collect::<Option<_>>()?
    } else {
        std::thread::scope(|scope| {
            let tasks = names
                .chunks(names.len().div_ceil(budget.workers()))
                .map(|chunk| {
                    scope.spawn(move || chunk.iter().map(check).collect::<Option<Vec<_>>>())
                })
                .collect::<Vec<_>>();
            let mut results = Vec::with_capacity(names.len());
            for task in tasks {
                results.extend(task.join().ok()??);
            }
            Some(results)
        })?
    };
    // On case-insensitive volumes both spellings of a rename can resolve
    // to the same live inode. Only enumeration knows the surviving spelling.
    let mut seen = HashSet::new();
    if stats.iter().flatten().any(|(ino, _)| !seen.insert(*ino)) {
        return None;
    }
    Some(
        stats
            .into_iter()
            .map(|m| m.map(|(_, sizes)| sizes))
            .collect(),
    )
}

impl CompactTree {
    pub(super) fn patch_dense(
        &mut self,
        run: &Run,
        links: &Links,
        parent: &Path,
        names: &BTreeSet<OsString>,
        details: &mut FileDetails,
        budget: &Arc<ScanBudget>,
    ) -> Option<()> {
        let id = links.find(self, parent)?;
        let d = self.dirs[id as usize];
        let dev = self.devices[d.dev_idx as usize];
        let key = (dev, d.ino);
        let limit = self.meta.sample_limit.as_ref()?.allocated_bytes;
        if d.direct_files < MIN_FILES
            || names.is_empty()
            || self.meta.hardlinks().at(id).next().is_some()
            || self
                .meta
                .exclusions
                .iter()
                .any(|i| Path::new(&i.path).parent() == Some(parent))
            || scope_excluded(run, parent)
            || excluded(parent)
            || internal_cache_path(parent)
            || links
                .children(id)
                .any(|c| self.dirs[c as usize].alive && names.contains(self.name(c)))
        {
            return None;
        }
        let verify_parent = || {
            let m = InventoryMeta::read_with_budget(parent, Some(budget)).ok()?;
            (m.directory && !m.symlink && !m.dataless && (m.device, m.inode) == key)
                .then_some(m.allocated)
        };
        let own = verify_parent()?;
        let dir = self.meta.dense_dirs.get_verified(key, d.into())?;
        let stats = stat_names(run, parent, names, budget, dev, limit)?;
        // ENOENT for the leaf must not hide a parent replacement mid-batch.
        if verify_parent()? != own {
            return None;
        }
        let mut files = d.direct_files;
        let mut alloc = d.direct_alloc.checked_sub(d.own_alloc)?.checked_add(own)?;
        let mut logical = d.direct_logical;
        for (name, new) in names.iter().zip(&stats) {
            if let Some(&(a, l)) = dir.entries.get(name.as_encoded_bytes()) {
                if a >= limit {
                    return None;
                }
                files = files.checked_sub(1)?;
                alloc = alloc.checked_sub(a)?;
                logical = logical.checked_sub(l)?;
            } else if dir.ambiguous_spelling(name.as_encoded_bytes()) {
                return None;
            }
            if let Some((a, l)) = *new {
                files = files.checked_add(1)?;
                alloc = alloc.checked_add(a)?;
                logical = logical.checked_add(l)?;
            }
        }
        // All fallible checks precede mutations, including rank and arithmetic.
        // Payloads decoded from CUBC do not carry their byte-accounting field.
        if details.bytes == 0 && !details.rows.is_empty() {
            details.bytes = details
                .rows
                .keys()
                .map(|p| FileDetails::cost(Path::new(p)))
                .sum();
        }
        for name in names {
            let path = parent.join(name);
            if details.rows.remove(&string(&path)).is_some() {
                details.bytes = details.bytes.saturating_sub(FileDetails::cost(&path));
            }
        }
        for (name, new) in names.iter().zip(stats) {
            let bytes = name.as_encoded_bytes();
            if let Some((a, l)) = new {
                if let Some(value) = dir.entries.get_mut(bytes) {
                    *value = (a, l);
                } else {
                    dir.spellings.add(bytes);
                    dir.entries.insert(bytes.into(), (a, l));
                }
                details.retain(&parent.join(name), a, l, run.file_detail_limit_mib);
            } else if dir.entries.remove(bytes).is_some() {
                dir.spellings.remove(bytes);
            }
        }
        dir.direct_files = files;
        dir.direct_alloc = alloc;
        dir.direct_logical = logical;
        dir.own_alloc = own;
        let row = &mut self.dirs[id as usize];
        row.direct_files = files;
        row.direct_alloc = alloc;
        row.direct_logical = logical;
        row.own_alloc = own;
        let ledger = &mut self.meta.dense_dirs;
        ledger.invalidate(key);
        ledger.files = ledger.files - d.direct_files as usize + files as usize;
        if files < MIN_FILES {
            ledger.remove(key);
        }
        ledger.trim();
        Some(())
    }
}

#[cfg(test)]
impl DenseDirLedger {
    pub(super) fn captured_files(&self) -> usize {
        self.files
    }

    pub(super) fn lazy_count(&self) -> usize {
        self.dirs
            .values()
            .filter(|e| matches!(e, Entry::Lazy(_)))
            .count()
    }
}
