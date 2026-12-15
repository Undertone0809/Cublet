//! Alias runs are sorted by (device, inode, path). Index the first alias of
//! each run by its parents, so a directory event never walks unrelated paths.
use super::*;

type Inode = (u64, u64);

pub(super) fn unknown_parent() -> u32 {
    ROOT
}

impl Alias {
    fn key(&self) -> Inode {
        (self.dev, self.ino)
    }

    pub(super) fn compare(&self, other: &Self) -> std::cmp::Ordering {
        self.key()
            .cmp(&other.key())
            .then_with(|| self.path.cmp(&other.path))
    }

    #[cfg(target_os = "macos")]
    fn unchanged(&self) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(self.path.as_os_str().as_bytes()) else {
            return false;
        };
        let mut raw = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: path is NUL-terminated and lives through lstat. The kernel
        // initializes raw on success. Only compare metadata here; admitting
        // any new measurements still requires a verified directory scan.
        let stat = unsafe {
            if libc::lstat(path.as_ptr(), raw.as_mut_ptr()) != 0 {
                return false;
            }
            raw.assume_init()
        };
        stat.st_dev as u64 == self.dev
            && stat.st_ino == self.ino
            && (stat.st_blocks as u64).saturating_mul(512) == self.alloc
            && stat.st_size as u64 == self.logical
            && u64::from(stat.st_nlink) == self.links
            && stat.st_flags & 0x40000000 == 0 // SF_DATALESS
            && (stat.st_mode & libc::S_IFMT == libc::S_IFLNK) == self.symlink
    }

    #[cfg(not(target_os = "macos"))]
    fn unchanged(&self) -> bool {
        InventoryMeta::read_with_budget(&self.path, None).is_ok_and(|m| {
            (
                m.device,
                m.inode,
                m.allocated,
                m.logical,
                m.links,
                m.symlink,
            ) == (
                self.dev,
                self.ino,
                self.alloc,
                self.logical,
                self.links,
                self.symlink,
            ) && !m.dataless
        })
    }
}

#[derive(Default)]
pub(super) struct HardlinkIndex {
    parents: Vec<(u32, u32)>,
    pub(super) owners: Vec<u32>,
    external: Vec<u32>,
    pub(super) samples: Vec<u32>,
}

impl HardlinkIndex {
    fn new(aliases: &[Alias]) -> Self {
        let mut index = Self::default();
        index.parents.reserve_exact(aliases.len());
        // Only these owners can displace a non-link from the visible top
        // files. Retain offsets rather than constructing paths on every patch.
        let mut best = std::collections::BinaryHeap::new();
        let mut start = 0;
        for group in aliases.chunk_by(|a, b| a.key() == b.key()) {
            index.owners.push(start);
            let owner = &group[0];
            if !owner.symlink {
                // rank() compares serialized path strings, while Path::cmp
                // compares components. Borrow UTF-8 names without allocating.
                let candidate = (
                    std::cmp::Reverse(owner.alloc),
                    owner.path.to_string_lossy(),
                    start,
                );
                if best.len() < MAX_LARGE_FILES {
                    best.push(candidate);
                } else if candidate < *best.peek().unwrap() {
                    *best.peek_mut().unwrap() = candidate;
                }
            }
            if group.len() as u64 != group[0].links {
                index.external.push(start);
            }
            index
                .parents
                .extend(group.iter().map(|a| (a.parent, start)));
            start += group.len() as u32;
        }
        index.samples = best.into_iter().map(|(_, _, i)| i).collect();
        index.parents.sort_unstable();
        index.parents.dedup();
        index
    }

    pub(super) fn at(&self, parent: u32) -> impl Iterator<Item = u32> + '_ {
        let i = self.parents.partition_point(|&(p, _)| p < parent);
        self.parents[i..]
            .iter()
            .take_while(move |&&(p, _)| p == parent)
            .map(|&(_, start)| start)
    }
}

impl TreeMeta {
    pub(super) fn hardlinks(&self) -> &HardlinkIndex {
        self.hardlink_index
            .get_or_init(|| Arc::new(HardlinkIndex::new(&self.hardlink_aliases)))
    }

    fn group(&self, start: u32) -> &[Alias] {
        let tail = &self.hardlink_aliases[start as usize..];
        &tail[..tail.partition_point(|a| a.key() == tail[0].key())]
    }

    fn group_for(&self, key: Inode) -> &[Alias] {
        let i = self.hardlink_aliases.partition_point(|a| a.key() < key);
        let tail = &self.hardlink_aliases[i..];
        &tail[..tail.partition_point(|a| a.key() == key)]
    }
}

impl CompactTree {
    // CUBT files saved by older builds have paths but no parent IDs. Restore
    // these once. For new bodies check the ID against its path from leaf to
    // root without searching sibling lists in wide directories.
    pub(super) fn restore_alias_parents(&mut self) -> Option<()> {
        let mut links = None;
        for i in 0..self.meta.hardlink_aliases.len() {
            let a = &self.meta.hardlink_aliases[i];
            let mut path = a.path.parent()?;
            if a.parent == ROOT {
                let id = links
                    .get_or_insert_with(|| Links::new(self))
                    .find(self, path)?;
                self.meta.hardlink_aliases[i].parent = id;
                continue;
            }
            let mut id = a.parent;
            loop {
                let d = self.dirs.get(id as usize)?;
                if !d.alive {
                    return None;
                }
                if d.parent == ROOT {
                    if path != Path::new(self.name(id)) {
                        return None;
                    }
                    break;
                }
                if path.file_name()? != self.name(id) {
                    return None;
                }
                path = path.parent()?;
                id = d.parent;
            }
        }
        self.meta
            .hardlink_aliases
            .is_sorted_by(|a, b| !a.compare(b).is_gt())
            .then_some(())
    }

    pub(super) fn has_alias(&self, key: Inode) -> bool {
        self.meta
            .hardlink_aliases
            .binary_search_by_key(&key, Alias::key)
            .is_ok()
    }

    pub(super) fn external_count(&self) -> usize {
        self.meta.hardlinks().external.len()
    }

    // Shared by empty event batches and normal patching. Keep the changed
    // group offsets so we never stat a partial inode twice on a quiet scan.
    pub(super) fn changed_external_links(&self) -> Vec<u32> {
        let external = &self.meta.hardlinks().external;
        let check = |ids: &[u32]| {
            ids.iter()
                .copied()
                .filter(|&i| !self.meta.hardlink_aliases[i as usize].unchanged())
                .collect::<Vec<_>>()
        };
        if external.len() <= 256 {
            return check(external);
        }
        std::thread::scope(|scope| {
            let tasks = external
                .chunks(external.len().div_ceil(8))
                .map(|chunk| scope.spawn(move || check(chunk)))
                .collect::<Vec<_>>();
            tasks.into_iter().flat_map(|t| t.join().unwrap()).collect()
        })
    }

    fn collect_groups(&self, links: &Links, id: u32, subtree: bool, groups: &mut HashSet<u32>) {
        let index = self.meta.hardlinks();
        if index.parents.is_empty() {
            return;
        }
        groups.extend(index.at(id));
        if subtree {
            let mut stack = links.children(id).collect::<Vec<_>>();
            while let Some(child) = stack.pop() {
                groups.extend(index.at(child));
                stack.extend(links.children(child));
            }
        }
    }

    pub(super) fn expand_hardlink_changes(
        &self,
        links: &Links,
        dirty: &mut BTreeSet<PathBuf>,
        recursive: &BTreeSet<PathBuf>,
        external: Vec<u32>,
    ) -> Option<()> {
        let mut groups = HashSet::new();
        for path in dirty.iter() {
            self.collect_groups(
                links,
                links.find(self, path)?,
                recursive.contains(path),
                &mut groups,
            );
        }
        for start in external {
            for a in self.meta.group(start) {
                let parent = a.path.parent()?;
                if !dirty.contains(parent) {
                    dirty.insert(self.resolve(links, parent)?);
                }
            }
        }
        for start in groups {
            let group = self.meta.group(start);
            if group.len() as u64 != group[0].links {
                continue;
            }
            for a in group {
                let parent = a.path.parent()?;
                if !dirty.contains(parent) && !a.unchanged() {
                    dirty.insert(self.resolve(links, parent)?);
                }
            }
        }
        Some(())
    }

    // A non-recursive event on a directory can reveal a whole deleted
    // subtree. Its aliases may have become singletons in surviving siblings.
    pub(super) fn prune(
        &mut self,
        links: &Links,
        child: u32,
        recursive: bool,
        pending: &mut VecDeque<(u32, PathBuf, bool)>,
    ) -> Option<bool> {
        let mut groups = HashSet::new();
        let mut stack = vec![child];
        while let Some(id) = stack.pop() {
            let dir = &mut self.dirs[id as usize];
            if dir.direct_files >= dense::MIN_FILES {
                self.meta
                    .dense_dirs
                    .remove((self.devices[dir.dev_idx as usize], dir.ino));
            }
            dir.alive = false;
            stack.extend(links.children(id));
            // A recursive event already checked surviving siblings before
            // scanning. Only need to know whether the index will change.
            if !recursive || groups.is_empty() {
                groups.extend(self.meta.hardlinks().at(id));
            }
        }
        if groups.is_empty() || recursive {
            return Some(!groups.is_empty());
        }
        let mut parents = BTreeSet::new();
        for start in groups {
            let group = self.meta.group(start);
            if group.len() as u64 != group[0].links {
                continue;
            }
            for a in group {
                if self.dirs[a.parent as usize].alive && !a.unchanged() {
                    parents.insert(a.path.parent()?);
                }
            }
        }
        for parent in parents {
            let resolved = self.resolve(links, parent)?;
            pending.push_back((links.find(self, &resolved)?, resolved, false));
        }
        Some(true)
    }

    pub(super) fn reconcile_aliases(
        &mut self,
        links: &Links,
        aliases: Vec<Alias>,
        refreshed: &HashSet<u32>,
        removed: bool,
    ) -> Option<HashSet<Inode>> {
        // A dirty directory usually still has exactly the same aliases.
        // Keep the index (including the sample ranking) in that case.
        if !removed {
            let meta = &self.meta;
            let old = refreshed.iter().flat_map(|&parent| {
                meta.hardlinks().at(parent).flat_map(move |start| {
                    meta.group(start).iter().filter(move |a| a.parent == parent)
                })
            });
            let mut expected = old
                .map(|a| (a.path.as_path(), a))
                .collect::<HashMap<_, _>>();
            if expected.len() == aliases.len()
                && aliases
                    .iter()
                    .all(|a| expected.remove(a.path.as_path()) == Some(a))
            {
                return Some(aliases.iter().map(Alias::key).collect());
            }
        }
        let mut affected = HashSet::new();
        let mut observed = HashMap::new();
        let mut new = HashSet::new();
        for a in &aliases {
            let measurement = (a.alloc, a.logical, a.links, a.symlink);
            if observed
                .insert(a.key(), measurement)
                .is_some_and(|prior| prior != measurement)
            {
                return None;
            }
            if !self.has_alias(a.key()) {
                new.insert(a.key());
            }
            affected.insert(a.key());
        }
        let old = &mut self.meta.hardlink_aliases;
        old.retain(|a| {
            if !self.dirs[a.parent as usize].alive || refreshed.contains(&a.parent) {
                affected.insert(a.key());
                false
            } else {
                true
            }
        });
        if affected.is_empty() {
            return Some(affected);
        }
        self.meta.hardlink_index.take();
        // A new name can be the only reported change for an existing group.
        // Verify surviving names and update their measurements before the
        // lexicographically first path takes ownership of the inode.
        for (key, measurement) in observed {
            let start = self
                .meta
                .hardlink_aliases
                .partition_point(|a| a.key() < key);
            let mut i = start;
            while let Some(a) = self.meta.hardlink_aliases.get(i).filter(|a| a.key() == key) {
                if (a.alloc, a.logical, a.links, a.symlink) == measurement {
                    // Unchanged aliases need no descriptor walk. A new name
                    // may have silently replaced a different old name.
                    if !a.unchanged() {
                        return None;
                    }
                    i += 1;
                    continue;
                }
                let parent = a.path.parent()?;
                if self.resolve(links, parent)? != parent {
                    return None;
                }
                let m = InventoryMeta::read_with_budget(&a.path, None).ok()?;
                if m.dataless
                    || m.directory
                    || (m.device, m.inode) != key
                    || (m.allocated, m.logical, m.links, m.symlink) != measurement
                {
                    return None;
                }
                let a = &mut self.meta.hardlink_aliases[i];
                (a.alloc, a.logical, a.links, a.symlink) = measurement;
                i += 1;
            }
        }
        self.meta.hardlink_aliases.extend(aliases);
        self.meta.hardlink_aliases.sort_by(Alias::compare);
        // Unknown partial groups could be charged twice if an old singleton
        // fell outside the bounded file detail index.
        for key in new {
            let group = self.meta.group_for(key);
            if group.len() as u64 != group[0].links {
                return None;
            }
        }
        Some(affected)
    }

    pub(super) fn update_alias_details(
        &self,
        affected: HashSet<Inode>,
        changed: &mut HashSet<PathBuf>,
        details: &mut FileDetails,
    ) {
        for key in affected {
            for (i, a) in self.meta.group_for(key).iter().enumerate() {
                if let Some(row) = a.path.to_str().and_then(|path| details.rows.get_mut(path)) {
                    *row = if i == 0 { (a.alloc, a.logical) } else { (0, 0) };
                }
                for parent in a.path.ancestors().skip(1) {
                    if !changed.insert(parent.to_owned()) {
                        break;
                    }
                }
            }
        }
    }
}
