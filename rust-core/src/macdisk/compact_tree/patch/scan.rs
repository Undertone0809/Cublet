//! Enumerate independent layers read-only. Only the ordered merge in patch()
//! assigns directory IDs, prunes descendants and enqueues the next frontier.
use super::*;

pub(in crate::macdisk::compact_tree) struct Layer {
    pub direct: CompactDir,
    pub children: Vec<(PathBuf, InventoryMeta)>,
    pub aliases: Vec<Alias>,
    pub samples: Vec<DiskEntry>,
}

impl CompactTree {
    pub(in crate::macdisk::compact_tree) fn scan_batch(
        &self,
        run: &Run,
        scratch: &Run,
        budget: &Arc<ScanBudget>,
        jobs: &[(u32, PathBuf, bool)],
    ) -> Option<Vec<Layer>> {
        let next = AtomicUsize::new(0);
        let scan = || {
            let mut worker = ScanWorker::new(scratch);
            let mut layers = vec![];
            while let Some((id, path, _)) = jobs.get({
                // Claim one job at a time: adjacent directories can differ by
                // orders of magnitude in their getattrlistbulk workload.
                next.fetch_add(1, Ordering::Relaxed)
            }) {
                let layer = self.read_layer(run, scratch, budget, &mut worker, *id, path)?;
                layers.push((*id, layer));
            }
            Some(layers)
        };
        let workers = budget.workers().min(jobs.len());
        if workers <= 1 {
            return Some(scan()?.into_iter().map(|(_, layer)| layer).collect());
        }
        std::thread::scope(|scope| {
            let threads = (1..workers).map(|_| scope.spawn(scan)).collect::<Vec<_>>();
            let mut results: HashMap<_, _> = scan()?.into_iter().collect();
            for thread in threads {
                results.extend(thread.join().ok()??);
            }
            jobs.iter().map(|(id, _, _)| results.remove(id)).collect()
        })
    }

    fn read_layer(
        &self,
        run: &Run,
        scratch: &Run,
        budget: &Arc<ScanBudget>,
        worker: &mut ScanWorker,
        id: u32,
        path: &Path,
    ) -> Option<Layer> {
        let root = self.meta.roots.iter().find(|r| path.starts_with(r))?;
        if run.cancelled.load(Ordering::Relaxed)
            || path.strip_prefix(root).ok()?.components().count() > MAX_DIRECTORY_HANDLES
            || scope_excluded(run, path)
            || excluded(path)
            || internal_cache_path(path)
        {
            return None;
        }
        let old = self.dirs[id as usize];
        let meta = InventoryMeta::read_with_budget(path, Some(budget)).ok()?;
        if !meta.directory
            || meta.dataless
            || meta.symlink
            || old.ino != meta.inode
            || self.devices[old.dev_idx as usize] != meta.device
        {
            return None;
        }
        let mut frame =
            DirectoryFrame::open_verified(path, run.allow_protected, &meta, Some(budget)).ok()?;
        let mut progress = worker.progress(root);
        let rules = ChildRules::new(path, run.allow_protected, worker.home.as_deref());
        worker.begin_compact(&mut frame, &meta, None);
        let mut children = vec![];
        // After the ordered merge, update_alias_details assigns the global owner.
        let seen = Mutex::new(HardlinkOwners::new());
        while let Some(step) = read_child(
            scratch,
            worker,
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
                worker.dense.discard(&mut frame.dense_mark);
                return None;
            }
            if let ChildStep::Directory(child, m) = step {
                children.push((child, m));
            }
        }
        flush_file_details(scratch, &mut progress);
        // Return only the small layer. All workers immediately admit their
        // completed captures to one capped ledger, just like a full scan.
        worker.close_compact(scratch, &mut frame);
        let shard = std::mem::take(worker.shard.as_mut()?);
        Some(Layer {
            direct: shard.tree.dirs[frame.compact_id? as usize],
            children,
            aliases: shard.tree.meta.hardlink_aliases,
            samples: shard.tree.meta.top_large_files,
        })
    }
}
