//! Patch a private generation. No partial counters or directory deletions are
//! published if a descriptor check fails or an event cannot be reconciled.
use super::*;
mod scan;

impl CompactTree {
    // Resolve events against the old snapshot first. A removal or an event
    // below a newly created path dirties the nearest surviving parent.
    pub(super) fn resolve(&self, links: &Links, requested: &Path) -> Option<PathBuf> {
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
            // On case-insensitive APFS the old path can still open the same
            // inode after a rename. Enumerate its parent for the new spelling,
            // even when only a descendant under the old spelling was reported.
            #[cfg(target_os = "macos")]
            if d.parent != ROOT && !dense::matches_leaf_name(&current, self.name(id))? {
                return current.parent().map(Path::to_owned);
            }
        }
        Some(current)
    }

    // On a case-insensitive volume an unrecognized spelling can refer to
    // an existing child. Rebuild just that child when merging its parent:
    // a direct parent scan would otherwise skip an unchanged inode, or race
    // a second job for the old spelling of a renamed directory.
    fn alternate_child(
        &self,
        run: &Run,
        links: &Links,
        resolved: &Path,
        requested: &Path,
    ) -> Option<u32> {
        let name = requested.strip_prefix(resolved).ok()?.iter().next()?;
        let child = resolved.join(name);
        let parent = links.find(self, resolved)?;
        if scope_excluded(run, &child) || excluded(&child) || internal_cache_path(&child) {
            return None;
        }
        let m = InventoryMeta::read_with_budget(&child, None).ok()?;
        if !m.directory || m.symlink || m.dataless {
            return None;
        }
        links.children(parent).find(|&id| {
            let d = self.dirs[id as usize];
            d.ino == m.inode
                && self.devices[d.dev_idx as usize] == m.device
                && self.name(id) != name
        })
    }

    #[cfg(test)]
    pub(super) fn patch(
        &mut self,
        run: &Run,
        delta: &fsevents::Delta,
        cache: Cache,
    ) -> Option<Cache> {
        self.patch_with_external(run, delta, cache, self.changed_external_links())
    }

    pub(super) fn patch_with_external(
        &mut self,
        run: &Run,
        delta: &fsevents::Delta,
        mut cache: Cache,
        external: Vec<u32>,
    ) -> Option<Cache> {
        self.meta.body_digest.take();
        let loading = Instant::now();
        // This adjacency belongs to the immutable tree generation, so its
        // lifetime follows the tree when a resident predecessor is consumed.
        let links = self
            .meta
            .links
            .take()
            .unwrap_or_else(|| Arc::new(Links::new(self)));
        let mut dirty = BTreeSet::new();
        let mut recursive = BTreeSet::new();
        let mut replace = HashSet::new();
        let mut check_spelling =
            |resolved: &Path, requested: &Path, recursive: &mut BTreeSet<PathBuf>| {
                if resolved != requested {
                    if let Some(id) = self.alternate_child(run, &links, resolved, requested) {
                        replace.insert(id);
                        recursive.insert(resolved.join(self.name(id)));
                    }
                }
            };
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
                } else {
                    check_spelling(&resolved, path, &mut recursive);
                }
                dirty.insert(resolved);
            }
        }
        let budget =
            ScanBudget::acquire(self.meta.roots.len(), scan_workers(), &run.cancelled).ok()??;
        let mut changed = HashSet::new();
        let mut dense_paths = Vec::new();
        for (parent, names) in &delta.dirty_files {
            if !self.meta.roots.iter().any(|root| parent.starts_with(root))
                || parent
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return None;
            }
            if internal_cache_path(parent) {
                continue;
            }
            let resolved = self.resolve(&links, parent)?;
            if resolved != *parent {
                check_spelling(&resolved, parent, &mut recursive);
                dirty.insert(resolved);
            } else {
                dense_paths.push((parent, names));
            }
        }
        run.compact.trace.add("load_ms", loading.elapsed());
        let dense_start = Instant::now();
        let (mut dense_dirs, mut dense_files) = (0, 0);
        for (parent, names) in dense_paths {
            if dirty.contains(parent) || parent.ancestors().any(|p| recursive.contains(p)) {
                continue;
            }
            if self
                .patch_dense(run, &links, parent, names, &mut cache.file_details, &budget)
                .is_some()
            {
                dense_dirs += 1;
                dense_files += names.len();
                changed.extend(parent.ancestors().map(Path::to_owned));
            } else {
                dirty.insert(parent.clone());
            }
        }
        run.compact.trace.add("scan_ms", dense_start.elapsed());
        run.compact.trace.count("dense_dirs", dense_dirs);
        run.compact.trace.count("dense_files", dense_files);
        let hardlink_start = Instant::now();
        self.expand_hardlink_changes(&links, &mut dirty, &recursive, external)?;
        run.compact
            .trace
            .add("hardlink_ms", hardlink_start.elapsed());
        run.compact
            .trace
            .count("dirty_dirs", dirty.len() + dense_dirs);
        let scan_start = Instant::now();
        if dirty.is_empty() && changed.is_empty() {
            let _ = self.meta.links.set(links);
            return Some(cache);
        }
        let mut pending = VecDeque::new();
        for path in &dirty {
            if !path.ancestors().skip(1).any(|p| recursive.contains(p)) {
                let id = links.find(self, path)?;
                if replace.contains(&id) {
                    continue;
                }
                pending.push_back((id, path.clone(), recursive.contains(path)));
            }
        }
        let initial = self.dirs.len();
        let mut removed = HashSet::<PathBuf>::new();
        let mut removed_aliases = false;
        let mut refreshed = HashSet::new();
        let mut refreshed_ids = HashSet::new();
        let mut added = vec![];
        let mut sought = HashSet::new();
        let mut samples = vec![];
        let mut aliases = vec![];
        let mut issues = vec![];
        let root_details = &cache.file_details;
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
        while !pending.is_empty() {
            // Bound outstanding layer buffers even for a wide recursive event.
            let jobs: Vec<_> = pending
                .drain(..pending.len().min(budget.workers() * 16))
                .filter(|(id, path, _)| {
                    self.dirs[*id as usize].alive
                        && refreshed.insert(path.clone())
                        && refreshed_ids.insert(*id)
                })
                .collect();
            let layers = self.scan_batch(run, &scratch, &budget, &jobs)?;
            for ((id, path, subtree), layer) in jobs.into_iter().zip(layers) {
                if !self.dirs[id as usize].alive || run.cancelled.load(Ordering::Relaxed) {
                    return None;
                }
                let mut existing = HashMap::new();
                if (id as usize) < initial {
                    for child in links.children(id) {
                        existing.insert(self.name(child).to_owned(), child);
                    }
                }
                for (child, m) in layer.children {
                    if let Some(old_id) = existing.remove(child.file_name()?) {
                        let prior = self.dirs[old_id as usize];
                        if !subtree
                            && !replace.contains(&old_id)
                            && prior.ino == m.inode
                            && self.devices[prior.dev_idx as usize] == m.device
                        {
                            continue;
                        }
                        removed_aliases |= self.prune(&links, old_id, subtree, &mut pending)?;
                        removed.insert(child.clone());
                    }
                    let new_id = self.add_dir(&child, &m, id)?;
                    added.push((new_id, child.clone()));
                    pending.push_back((new_id, child, true));
                }
                for (name, child) in existing {
                    removed_aliases |= self.prune(&links, child, subtree, &mut pending)?;
                    removed.insert(path.join(name));
                }
                samples.extend(layer.samples);
                // A new link may be the only name in the event batch. Find a
                // former singleton from retained history, then remeasure its
                // parent through exactly the same descriptor/policy path.
                for mut alias in layer.aliases {
                    alias.parent = id;
                    let key = (alias.dev, alias.ino);
                    if !self.has_alias(key) && sought.insert(key) && alias.links > 1 {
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
                let direct = layer.direct;
                // Invalidate every rescanned row, including ineligible or
                // evicted captures. Only the admitted replacements survive.
                let old = self.dirs[id as usize];
                self.meta
                    .dense_dirs
                    .remove((self.devices[old.dev_idx as usize], old.ino));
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
            let captures = std::mem::take(&mut *scratch.compact.captured_dense.lock().ok()?);
            self.meta.dense_dirs.merge_captures(captures);
            if samples.len() > SAMPLE_RESERVE {
                samples.sort_unstable_by(rank);
                samples.truncate(SAMPLE_RESERVE);
            }
        }
        drop(budget);
        issues.append(&mut *scratch.compact.issues.lock().ok()?);
        issues.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        run.compact.trace.add("scan_ms", scan_start.elapsed());
        let hardlink_start = Instant::now();
        let invalid = |p: &Path| {
            p.parent().is_some_and(|v| refreshed.contains(v))
                || (!removed.is_empty() && p.ancestors().any(|v| removed.contains(v)))
        };
        self.meta
            .exclusions
            .retain(|i| !invalid(Path::new(&i.path)));
        self.meta.exclusions.extend(issues);
        let affected = self.reconcile_aliases(&links, aliases, &refreshed_ids, removed_aliases)?;
        run.compact
            .trace
            .add("hardlink_ms", hardlink_start.elapsed());
        let snapshot_start = Instant::now();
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
        // A dense-only edit leaves all other rows in place. Re-admit them
        // only when a smaller policy no longer fits the inherited history.
        let (max_rows, max_bytes) = FileDetails::limits(run.file_detail_limit_mib);
        if !refreshed.is_empty()
            || !removed.is_empty()
            || cache.file_details.rows.len() > max_rows
            || cache.file_details.bytes > max_bytes
        {
            cache
                .file_details
                .retain_unchanged(run.file_detail_limit_mib, invalid);
        }
        for (name, (bytes, logical)) in scratch.file_details.lock().ok()?.rows.drain() {
            if !cache.file_details.retain(
                Path::new(&name),
                bytes,
                logical,
                run.file_detail_limit_mib,
            ) {
                break;
            }
        }
        run.compact
            .trace
            .add("snapshot_ms", snapshot_start.elapsed());
        let rollup_start = Instant::now();
        let links = if added.is_empty() && removed.is_empty() {
            links
        } else {
            Arc::new(Links::new(self))
        };
        self.update_alias_details(affected, &mut changed, &mut cache.file_details);
        self.rollup()?;
        run.compact.trace.add("rollup_ms", rollup_start.elapsed());
        let snapshot_start = Instant::now();
        if !removed.is_empty() {
            cache
                .index
                .retain(|name, _| !Path::new(name).ancestors().any(|p| removed.contains(p)));
        }
        for path in &changed {
            if let Some(row) = path.to_str().and_then(|s| cache.index.get_mut(s)) {
                *row = self.row(links.find(self, path)?, path);
            }
        }
        let home = home().ok();
        let s = &mut cache.snapshot;
        if !removed.is_empty() {
            s.entries
                .retain(|r| !Path::new(&r.path).ancestors().any(|p| removed.contains(p)));
        }
        // File samples are reselected from the reserve even without removals.
        s.entries.retain(|r| r.kind != "file");
        for row in &mut s.entries {
            let p = Path::new(&row.path);
            if changed.contains(p) {
                *row = self.row(links.find(self, p)?, p);
            }
        }
        let user_apps = home.as_ref().map(|p| p.join("Applications"));
        let installed = |p: &Path| installed_application(p, user_apps.as_deref());
        let mut bundle_changed = dirty.iter().any(|p| {
            p == Path::new("/Applications")
                || Some(p) == user_apps.as_ref()
                || (installed(p) && p.ancestors().any(primary_application))
        });
        let support_dirs = home.as_ref().map(|p| {
            [
                p.join("Library/Application Support"),
                p.join("Library/Containers"),
            ]
        });
        let support_changed = support_dirs
            .as_ref()
            .is_some_and(|groups| groups.iter().any(|p| changed.contains(p)));
        let mut associations_changed = support_dirs.as_ref().is_some_and(|groups| {
            groups.iter().any(|group| {
                removed
                    .iter()
                    .any(|path| group.starts_with(path) || path.parent() == Some(group))
                    || added.iter().any(|(_, path)| path.parent() == Some(group))
            })
        });
        if !removed.is_empty() {
            s.applications.retain(|a| {
                let p = Path::new(&a.path);
                if p.ancestors().any(|p| removed.contains(p)) {
                    bundle_changed |= installed(p);
                    associations_changed = true;
                    return false;
                }
                true
            });
        }
        for app in &mut s.applications {
            let p = Path::new(&app.path);
            if changed.contains(p) {
                app.bundle_bytes = self.dirs[links.find(self, p)? as usize].rollup_alloc;
                bundle_changed |= installed(p);
                associations_changed = true;
            }
        }
        let mut limited = s.issues.iter().any(|i| i.kind == "summary-limit");
        if !added.is_empty() {
            let mut bytes: usize = s.entries.iter().map(entry_bytes).sum();
            let mut budget = IndexBudget::default();
            for p in cache.index.keys().map(Path::new) {
                let root = self.meta.roots.iter().find(|r| p.starts_with(r))?;
                budget.retain(p, root, Some(root) == home.as_ref());
            }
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
                        bundle_changed |= installed(&path);
                        associations_changed = true;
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
        let totals = self.totals(&links);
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
        if bundle_changed || associations_changed {
            s.applications = attribute_applications(
                run,
                &s.entries,
                std::mem::take(&mut s.applications),
                bundle_changed,
            );
        } else if support_changed {
            // Updated summary rows already contain CompactTree rollups. Index
            // them once so a large Containers directory isn't searched once
            // per app. An omitted shallow row can still be resolved in CUBT.
            let rows: HashMap<_, _> = s
                .entries
                .iter()
                .map(|row| (row.path.as_str(), row.allocated_bytes))
                .collect();
            for app in &mut s.applications {
                app.support_bytes = app
                    .associated_paths
                    .iter()
                    .filter_map(|p| {
                        rows.get(p.as_str()).copied().or_else(|| {
                            let id = links.find(self, Path::new(p))?;
                            Some(self.dirs[id as usize].rollup_alloc)
                        })
                    })
                    .sum();
            }
        }
        if !removed.is_empty() {
            self.compact_if_needed();
        }
        if self.dirs.len() == links.first.len() {
            let _ = self.meta.links.set(links);
        }
        run.compact
            .trace
            .add("snapshot_ms", snapshot_start.elapsed());
        Some(cache)
    }
}
