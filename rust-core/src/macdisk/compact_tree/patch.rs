//! Patch a private generation. No partial counters or directory deletions are
//! published if a descriptor check fails or an event cannot be reconciled.
use super::*;

impl CompactTree {
    fn prune(&mut self, links: &Links, id: u32) {
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            self.dirs[id as usize].alive = false;
            stack.extend(links.children(id));
        }
    }

    // Resolve events against the old snapshot first. A removal or an event
    // below a newly created path dirties the nearest surviving parent.
    fn resolve(&self, links: &Links, requested: &Path) -> Option<PathBuf> {
        let mut path = requested;
        while links.find(self, path).is_none() {
            path = path.parent()?;
        }
        let mut chain = vec![];
        let mut id = links.find(self, path)?;
        while id != ROOT {
            chain.push(id);
            id = self.dirs[id as usize].parent;
        }
        let mut current = PathBuf::new();
        for id in chain.into_iter().rev() {
            current.push(self.name(id));
            let d = self.dirs[id as usize];
            let matches = InventoryMeta::read_with_budget(&current, None).is_ok_and(|m| {
                m.directory
                    && !m.dataless
                    && !m.symlink
                    && m.device == self.devices[d.dev_idx as usize]
                    && m.inode == d.ino
                    && (d.parent == ROOT || !m.mount)
            });
            if !matches {
                return (d.parent != ROOT).then(|| current.parent().unwrap().to_owned());
            }
        }
        Some(current)
    }

    fn reconcile_aliases(&mut self, links: &Links, aliases: Vec<Alias>) -> Option<()> {
        // A new name can be the only event for a previously complete group.
        // Revalidate surviving names before rollup selects the first owner,
        // even when none of their parents appeared in the event batch.
        let mut observed = HashMap::new();
        for a in &aliases {
            let measurement = (a.alloc, a.logical, a.links, a.symlink);
            if observed
                .insert((a.dev, a.ino), measurement)
                .is_some_and(|prior| prior != measurement)
            {
                return None;
            }
        }
        let mut retained = std::mem::take(&mut self.meta.hardlink_aliases);
        for a in &mut retained {
            let Some(&measurement) = observed.get(&(a.dev, a.ino)) else {
                continue;
            };
            let parent = a.path.parent()?;
            if self.resolve(links, parent)? != parent {
                return None;
            }
            let m = InventoryMeta::read_with_budget(&a.path, None).ok()?;
            if m.dataless
                || m.directory
                || (m.device, m.inode) != (a.dev, a.ino)
                || (m.allocated, m.logical, m.links, m.symlink) != measurement
            {
                return None;
            }
            (a.alloc, a.logical, a.links, a.symlink) = measurement;
        }
        self.meta.hardlink_aliases = retained;
        self.meta.hardlink_aliases.extend(aliases);
        Some(())
    }

    pub(super) fn patch(
        &mut self,
        run: &Run,
        delta: &fsevents::Delta,
        mut cache: Cache,
    ) -> Option<Cache> {
        let links = Links::new(self);
        let mut dirty = BTreeSet::new();
        let mut recursive = BTreeSet::new();
        for (paths, subtree) in [(&delta.dirty_dirs, false), (&delta.dirty_subtrees, true)] {
            for path in paths {
                if !self.meta.roots.iter().any(|r| path.starts_with(r))
                    || path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return None;
                }
                if internal_cache_path(path) {
                    continue;
                }
                let resolved = self.resolve(&links, path)?;
                if subtree {
                    recursive.insert(resolved.clone());
                }
                dirty.insert(resolved);
            }
        }
        // Groups with every name inside the watch scope can only change
        // through an event in the group. A link outside the scope may also
        // change the inode, so check those groups even without an event.
        let original = dirty.clone();
        for group in self
            .meta
            .hardlink_aliases
            .chunk_by(|a, b| (a.dev, a.ino) == (b.dev, b.ino))
        {
            if group.len() as u64 == group[0].links
                && !group
                    .iter()
                    .any(|a| a.path.ancestors().skip(1).any(|p| original.contains(p)))
            {
                continue;
            }
            for a in group {
                let parent = a.path.parent()?;
                if dirty.contains(parent) {
                    continue;
                }
                let resolved = self.resolve(&links, parent)?;
                if resolved != parent
                    || !InventoryMeta::read_with_budget(&a.path, None).is_ok_and(|m| {
                        (m.device, m.inode, m.allocated, m.logical, m.links)
                            == (a.dev, a.ino, a.alloc, a.logical, a.links)
                            && !m.dataless
                    })
                {
                    dirty.insert(resolved);
                }
            }
        }
        if dirty.is_empty() {
            return Some(cache);
        }
        let mut pending = VecDeque::new();
        for path in &dirty {
            if !path.ancestors().skip(1).any(|p| recursive.contains(p)) {
                pending.push_back((
                    links.find(self, path)?,
                    path.clone(),
                    recursive.contains(path),
                ));
            }
        }
        let initial = self.dirs.len();
        let previous_links: HashSet<_> = self
            .meta
            .hardlink_aliases
            .iter()
            .map(|a| (a.dev, a.ino))
            .collect();
        let mut removed = HashSet::<PathBuf>::new();
        let mut refreshed = HashSet::new();
        let mut changed = HashSet::new();
        let mut added = vec![];
        let mut sought = HashSet::new();
        let mut samples = vec![];
        let mut aliases = vec![];
        let mut issues = vec![];
        let root_details = std::mem::take(&mut cache.file_details);
        let scratch = run_from_reopened_cache(
            Cache {
                index: HashMap::new(),
                file_details: Default::default(),
                snapshot: cache.snapshot.clone(),
                index_complete: false,
                key: cache.key.clone(),
                version: CACHE_VERSION,
            }
            .into(),
            run.allow_protected,
        );
        scratch.compact.recording.store(true, Ordering::Relaxed);
        scratch.file_details_full.store(false, Ordering::Relaxed);
        let mut worker = ScanWorker::new(&scratch);
        let seen = Mutex::new(HardlinkOwners::new());
        while let Some((id, path, subtree)) = pending.pop_front() {
            if run.cancelled.load(Ordering::Relaxed) {
                return None;
            }
            if !self.dirs[id as usize].alive || !refreshed.insert(path.clone()) {
                continue;
            }
            let root = self.meta.roots.iter().find(|r| path.starts_with(r))?;
            if path.strip_prefix(root).ok()?.components().count() > MAX_DIRECTORY_HANDLES
                || scope_excluded(run, &path)
                || excluded(&path)
                || internal_cache_path(&path)
            {
                return None;
            }
            let old = self.dirs[id as usize];
            let meta = InventoryMeta::read_with_budget(&path, None).ok()?;
            if !meta.directory
                || meta.dataless
                || meta.symlink
                || old.ino != meta.inode
                || self.devices[old.dev_idx as usize] != meta.device
            {
                return None;
            }
            let mut frame =
                DirectoryFrame::open_verified(&path, run.allow_protected, &meta, None).ok()?;
            let mut progress = worker.progress(root);
            let rules = ChildRules::new(&path, run.allow_protected, worker.home.as_deref());
            frame.compact_id = worker.shard.as_mut()?.begin(&path, &meta, None);
            let mut existing = HashMap::new();
            if (id as usize) < initial {
                for child in links.children(id) {
                    existing.insert(self.name(child).to_owned(), child);
                }
            }
            while let Some(step) = read_child(
                &scratch,
                &mut worker,
                &mut progress,
                &mut frame,
                &rules,
                &seen,
                meta.device,
                false,
            ) {
                if run.cancelled.load(Ordering::Relaxed)
                    || scratch.measurement_gap.load(Ordering::Relaxed)
                {
                    return None;
                }
                if let ChildStep::Directory(child, m) = step {
                    if let Some(old_id) = existing.remove(child.file_name()?) {
                        let prior = self.dirs[old_id as usize];
                        if !subtree
                            && prior.ino == m.inode
                            && self.devices[prior.dev_idx as usize] == m.device
                        {
                            continue;
                        }
                        self.prune(&links, old_id);
                        removed.insert(child.clone());
                    }
                    let new_id = self.add_dir(&child, &m, id)?;
                    added.push((new_id, child.clone()));
                    pending.push_back((new_id, child, true));
                }
            }
            for (name, child) in existing {
                self.prune(&links, child);
                removed.insert(path.join(name));
            }
            flush_file_details(&scratch, &mut progress);
            let shard = worker.shard.as_mut()?;
            // A new link may be the only name in the event batch. Find a
            // former singleton from retained history, then remeasure its
            // parent through exactly the same descriptor/policy path.
            for alias in shard.tree.meta.hardlink_aliases.drain(..) {
                let key = (alias.dev, alias.ino);
                if !previous_links.contains(&key) && sought.insert(key) && alias.links > 1 {
                    for (name, &(alloc, logical)) in &root_details.rows {
                        if (alloc, logical) != (alias.alloc, alias.logical) {
                            continue;
                        }
                        let candidate = Path::new(name);
                        let parent = candidate.parent()?;
                        if refreshed.contains(parent)
                            || removed.iter().any(|p| parent.starts_with(p))
                        {
                            continue;
                        }
                        let Some(parent_id) = links.find(self, parent) else {
                            continue;
                        };
                        if scope_excluded(run, candidate)
                            || excluded(candidate)
                            || self.resolve(&links, parent)?.as_path() != parent
                        {
                            continue;
                        }
                        if InventoryMeta::read_with_budget(candidate, None)
                            .is_ok_and(|m| (m.device, m.inode) == key)
                        {
                            pending.push_back((parent_id, parent.to_owned(), false));
                            break;
                        }
                    }
                }
                aliases.push(alias);
            }
            let direct = shard.tree.dirs[frame.compact_id? as usize];
            let d = &mut self.dirs[id as usize];
            d.direct_alloc = direct.direct_alloc;
            d.direct_logical = direct.direct_logical;
            d.direct_files = direct.direct_files;
            d.own_alloc = direct.own_alloc;
            for ancestor in path.ancestors() {
                if !changed.insert(ancestor.to_owned()) {
                    break;
                }
            }
        }
        let mut shard = worker.shard.take()?;
        samples.append(&mut shard.tree.meta.top_large_files);

        issues.append(&mut *scratch.compact.issues.lock().ok()?);
        let invalid = |p: &Path| {
            p.parent().is_some_and(|v| refreshed.contains(v))
                || p.ancestors().any(|v| removed.contains(v))
        };
        self.meta
            .exclusions
            .retain(|i| !invalid(Path::new(&i.path)));
        self.meta.exclusions.extend(issues);
        // An owner rename can change another directory's charge even if
        // its inode, link count and byte totals are all unchanged on disk.
        let affected: HashSet<_> = self
            .meta
            .hardlink_aliases
            .iter()
            .filter(|a| invalid(&a.path))
            .chain(&aliases)
            .map(|a| (a.dev, a.ino))
            .collect();
        self.meta.hardlink_aliases.retain(|a| !invalid(&a.path));
        self.reconcile_aliases(&links, aliases)?;
        // An unknown multi-link inode could still be charged as a singleton
        // in an untouched directory. Never publish an unproven double charge.
        let mut groups = HashMap::<_, u64>::new();
        for a in &self.meta.hardlink_aliases {
            *groups.entry((a.dev, a.ino)).or_default() += 1;
            if affected.contains(&(a.dev, a.ino)) {
                for parent in a.path.ancestors().skip(1) {
                    if !changed.insert(parent.to_owned()) {
                        break;
                    }
                }
            }
        }
        for a in &self.meta.hardlink_aliases {
            let key = (a.dev, a.ino);
            if !previous_links.contains(&key) && groups[&key] != a.links {
                // A previously unseen alias may be outside the scope, or
                // an omitted singleton may still own these bytes.
                return None;
            }
        }
        self.meta
            .top_large_files
            .retain(|r| !invalid(Path::new(&r.path)));
        self.meta.top_large_files.extend(samples);
        self.meta.top_large_files.sort_unstable_by(rank);
        self.meta.top_large_files.truncate(SAMPLE_RESERVE);
        if let Some(limit) = self.meta.top_large_files.get(SAMPLE_RESERVE - 1) {
            if self
                .meta
                .sample_limit
                .as_ref()
                .is_none_or(|old| rank(limit, old).is_lt())
            {
                self.meta.sample_limit = Some(limit.clone());
            }
        }
        for (name, (bytes, logical)) in root_details
            .rows
            .into_iter()
            .filter(|(p, _)| !invalid(Path::new(p)))
            .chain(scratch.file_details.lock().ok()?.rows.drain())
        {
            if !cache.file_details.retain(
                Path::new(&name),
                bytes,
                logical,
                run.file_detail_limit_mib,
            ) {
                break;
            }
        }
        let links = Links::new(self);
        self.rollup(&links, Some(&mut cache.file_details))?;
        cache
            .index
            .retain(|name, _| !Path::new(name).ancestors().any(|p| removed.contains(p)));
        for path in &changed {
            if let Some(row) = path.to_str().and_then(|s| cache.index.get_mut(s)) {
                *row = self.row(links.find(self, path)?, path);
            }
        }
        let mut budget = IndexBudget::default();
        let home = home().ok();
        for p in cache.index.keys().map(Path::new) {
            let root = self.meta.roots.iter().find(|r| p.starts_with(r))?;
            budget.retain(p, root, Some(root) == home.as_ref());
        }
        let s = &mut cache.snapshot;
        s.entries.retain(|r| {
            r.kind != "file" && !Path::new(&r.path).ancestors().any(|p| removed.contains(p))
        });
        for row in &mut s.entries {
            let p = Path::new(&row.path);
            if changed.contains(p) {
                *row = self.row(links.find(self, p)?, p);
            }
        }
        let mut refresh_apps = dirty.iter().any(|p| {
            installed_application(
                p,
                home.as_deref().map(|p| p.join("Applications")).as_deref(),
            ) || p == Path::new("/Applications")
                || home.as_ref().is_some_and(|h| {
                    p == &h.join("Applications")
                        || p.starts_with(h.join("Library/Application Support"))
                        || p.starts_with(h.join("Library/Containers"))
                })
        });
        s.applications
            .retain(|a| !Path::new(&a.path).ancestors().any(|p| removed.contains(p)));
        for app in &mut s.applications {
            let p = Path::new(&app.path);
            if changed.contains(p) {
                app.bundle_bytes = self.dirs[links.find(self, p)? as usize].rollup_alloc;
                refresh_apps = true;
            }
        }
        let mut bytes: usize = s.entries.iter().map(entry_bytes).sum();
        let mut limited = s.issues.iter().any(|i| i.kind == "summary-limit");
        for (id, path) in added {
            let root = self.meta.roots.iter().find(|r| path.starts_with(r))?;
            let is_home = Some(root) == home.as_ref();
            let retain = budget.retain(&path, root, is_home);
            if !retain {
                cache.index_complete = false;
            }
            let shallow = shallow_directory(&path, root, is_home);
            if retain || shallow {
                let row = self.row(id, &path);
                if primary_application(&path) {
                    s.applications.push(DiskApplication::from(&row));
                    refresh_apps = true;
                }
                if retain {
                    cache.index.insert(row.path.clone(), row.clone());
                }
                if shallow {
                    if s.entries.len() < MAX_SHALLOW_DIRECTORY_ROWS
                        && bytes + entry_bytes(&row) <= MAX_SHALLOW_BYTES
                    {
                        bytes += entry_bytes(&row);
                        s.entries.push(row);
                    } else {
                        limited = true;
                    }
                }
            }
        }
        s.issues.clear();
        s.issue_count = 0;
        if !cache.index_complete {
            issue(s,Path::new(""),"index-limit","Directory detail index reached its limit; scanning and summary byte totals continue for the full scope".into());
        }
        if limited {
            issue(s,Path::new(""),"summary-limit","Live directory summaries are bounded; scanning and totals continue for the full scope. Browse the directory index for further detail.".into());
        }
        for i in &self.meta.exclusions {
            issue(s, Path::new(&i.path), &i.kind, i.message.clone());
        }
        let totals = self.totals();
        s.allocated_bytes = totals.allocated;
        s.logical_bytes = totals.logical;
        s.scanned_directories = totals.directories;
        s.scanned_files = totals.files;
        s.coverage_complete = self.meta.exclusions.is_empty();
        for r in &mut s.entries {
            if s.roots.contains(&r.path) {
                r.complete = s.coverage_complete;
            }
        }
        let samples = self.samples();
        if self.meta.sample_limit.as_ref().is_some_and(|limit| {
            samples
                .get(MAX_LARGE_FILES - 1)
                .is_none_or(|last| rank(last, limit).is_gt())
        }) {
            // The last retained candidate was removed or displaced. The
            // next-largest unrecorded file cannot be inferred from totals.
            return None;
        }
        s.entries.extend(samples);
        s.entries.sort_unstable_by(rank);
        s.treemap_entries = self.projection(&links, s);
        if refresh_apps {
            for app in &mut s.applications {
                app.associated_paths.clear();
                app.support_bytes = 0;
            }
            *scratch.snapshot.lock().ok()? = s.clone();
            s.applications = application_attribution(&scratch);
        }
        self.compact_if_needed();
        Some(cache)
    }
}
