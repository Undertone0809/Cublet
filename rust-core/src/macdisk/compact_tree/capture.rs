//! Direct-file metadata is borrowed from the directory reader for one step.
//! Reuse two worker-local arenas across DFS frames. Only complete, dense
//! directories pay for owned keys and a hash table.
use super::*;

#[derive(Default)]
pub(in crate::macdisk) struct DenseCapture {
    dense_names: Vec<u8>,
    dense_entries: Vec<(u32, u16, u64, u64)>,
}

#[derive(Default)]
pub(in crate::macdisk) struct DenseMark {
    names: usize,
    entries: usize,
    dense_eligible: bool,
}

impl DenseCapture {
    fn begin(&self) -> DenseMark {
        DenseMark {
            names: self.dense_names.len(),
            entries: self.dense_entries.len(),
            dense_eligible: true,
        }
    }

    pub(in crate::macdisk) fn discard(&mut self, mark: &mut DenseMark) {
        if mark.dense_eligible {
            self.dense_names.truncate(mark.names);
            self.dense_entries.truncate(mark.entries);
            mark.dense_eligible = false;
        }
    }

    pub(in crate::macdisk) fn file(
        &mut self,
        mark: &mut DenseMark,
        name: &OsStr,
        meta: &InventoryMeta,
    ) {
        if !mark.dense_eligible {
            return;
        }
        if meta.links > 1 || self.dense_entries.len() - mark.entries >= dense::MAX_FILES {
            self.discard(mark);
            return;
        }
        let name = name.as_encoded_bytes();
        let (Ok(start), Ok(len)) = (self.dense_names.len().try_into(), name.len().try_into())
        else {
            self.discard(mark);
            return;
        };
        self.dense_names.extend_from_slice(name);
        self.dense_entries
            .push((start, len, meta.allocated, meta.logical));
    }

    fn snapshot(&self, mark: &DenseMark, tree: &CompactTree, id: u32) -> Option<DenseDir> {
        let rows = &self.dense_entries[mark.entries..];
        if rows.len() < dense::MIN_FILES as usize {
            return None;
        }
        let d = &tree.dirs[id as usize];
        if rows.len() != d.direct_files as usize {
            return None;
        }
        let mut spellings = dense::Spellings::default();
        let mut entries = HashMap::with_capacity(rows.len());
        for &(start, len, allocated, logical) in rows {
            let start = start as usize;
            let name = &self.dense_names[start..start + len as usize];
            spellings.add(name);
            // A concurrent mutation can produce duplicate directory records.
            if entries
                .insert(Box::<[u8]>::from(name), (allocated, logical))
                .is_some()
            {
                return None;
            }
        }
        Some(DenseDir {
            dev: tree.devices[d.dev_idx as usize],
            ino: d.ino,
            direct_files: d.direct_files,
            direct_alloc: d.direct_alloc,
            direct_logical: d.direct_logical,
            own_alloc: d.own_alloc,
            spellings,
            entries,
        })
    }
}

impl ScanWorker {
    pub(in crate::macdisk) fn begin_compact(
        &mut self,
        frame: &mut DirectoryFrame,
        meta: &InventoryMeta,
        parent: Option<u32>,
    ) {
        if let Some(shard) = &mut self.shard {
            frame.compact_id = shard.begin(&frame.path, meta, parent);
            frame.dense_mark = self.dense.begin();
        }
    }

    pub(super) fn take_dense(&mut self, frame: &mut DirectoryFrame) -> Option<DenseDir> {
        if !frame.dense_mark.dense_eligible {
            return None;
        }
        let result = frame.compact_id.and_then(|id| {
            self.dense
                .snapshot(&frame.dense_mark, &self.shard.as_ref()?.tree, id)
        });
        self.dense.discard(&mut frame.dense_mark);
        result
    }

    pub(in crate::macdisk) fn close_compact(&mut self, run: &Run, frame: &mut DirectoryFrame) {
        if let Some(dir) = self.take_dense(frame) {
            // All shards share one admission cap. Only qualifying directory
            // completions touch the lock, never individual file observations.
            run.compact.captured_dense.lock().unwrap().insert(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file() -> InventoryMeta {
        InventoryMeta {
            directory: false,
            symlink: false,
            allocated: 4096,
            logical: 17,
            device: 8,
            inode: 23,
            links: 1,
            dataless: false,
            mount: false,
        }
    }

    #[test]
    fn nested_disqualification_restores_parent_and_reuses_buffers() {
        let mut scratch = DenseCapture::default();
        let mut parent = scratch.begin();
        scratch.file(&mut parent, OsStr::new("outer"), &file());
        let mut child = scratch.begin();
        scratch.file(&mut child, OsStr::new("inner"), &file());
        let capacity = (
            scratch.dense_names.capacity(),
            scratch.dense_entries.capacity(),
        );
        scratch.file(
            &mut child,
            OsStr::new("link"),
            &InventoryMeta { links: 2, ..file() },
        );
        scratch.file(&mut child, OsStr::new("ignored"), &file());
        assert!(!child.dense_eligible);
        assert_eq!(scratch.dense_names, b"outer");
        assert_eq!(scratch.dense_entries.len(), 1);

        let mut sibling = scratch.begin();
        scratch.file(&mut sibling, OsStr::new("other"), &file());
        scratch.discard(&mut sibling);
        assert_eq!(scratch.dense_names, b"outer");
        assert!(parent.dense_eligible);
        scratch.discard(&mut parent);
        assert!(scratch.dense_names.is_empty() && scratch.dense_entries.is_empty());
        assert_eq!(
            capacity,
            (
                scratch.dense_names.capacity(),
                scratch.dense_entries.capacity()
            )
        );
    }

    #[test]
    fn only_complete_dense_slices_become_owned_entries() {
        let mut scratch = DenseCapture::default();
        let mut parent = scratch.begin();
        scratch.file(&mut parent, OsStr::new("not-in-child"), &file());
        let mut mark = scratch.begin();
        let mut tree = CompactTree::default();
        let root = Path::new("/dense");
        let id = tree
            .add_dir(
                root,
                &InventoryMeta {
                    directory: true,
                    ..file()
                },
                ROOT,
            )
            .unwrap();
        for n in 1..=dense::MIN_FILES {
            let name = n.to_string();
            scratch.file(&mut mark, OsStr::new(&name), &file());
            tree.file(id, root, OsStr::new(&name), &file());
            if n + 1 == dense::MIN_FILES {
                assert!(scratch.snapshot(&mark, &tree, id).is_none());
            }
        }
        let dir = scratch.snapshot(&mark, &tree, id).unwrap();
        assert_eq!(dir.entries.len(), dense::MIN_FILES as usize);
        assert_eq!(dir.entries.get(b"1".as_slice()), Some(&(4096, 17)));
        assert_eq!(
            dir.direct_alloc,
            dir.own_alloc + u64::from(dense::MIN_FILES) * 4096
        );
        assert_eq!(dir.direct_logical, u64::from(dense::MIN_FILES) * 17);
        scratch.file(&mut mark, OsStr::new("1"), &file());
        tree.file(id, root, OsStr::new("1"), &file());
        assert!(scratch.snapshot(&mark, &tree, id).is_none());
        scratch.discard(&mut mark);
        assert_eq!(scratch.dense_names, b"not-in-child");
    }
}
