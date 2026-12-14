use super::*;
use crate::macdisk::tests::fixture_run;
use std::io::Write;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "cublet-delta-{}-{}-{}",
                std::process::id(),
                now_ms(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn full(root: &Path) -> (Arc<Run>, CompactTree, Cache) {
    let run = fixture_run(root);
    let roots = vec![root.to_owned()];
    let key = cache_key(&roots, true);
    scan(run.clone(), roots, 4, &key, true);
    let snapshot = run.snapshot.lock().unwrap().clone();
    assert_eq!(snapshot.freshness, "verified", "{:?}", snapshot.issues);
    let tree = Arc::unwrap_or_clone(run.compact.tree.lock().unwrap().take().expect("full tree"));
    let cache = Cache {
        snapshot,
        key,
        version: CACHE_VERSION,
        index: run.index.lock().unwrap().clone(),
        index_complete: run.index_complete.load(Ordering::Relaxed),
        file_details: run.file_details.lock().unwrap().clone(),
    };
    (run, tree, cache)
}
fn comparable(cache: &Cache) -> Vec<u8> {
    let mut value = serde_json::to_value(&cache.snapshot).unwrap();
    for key in [
        "startedAtMs",
        "updatedAtMs",
        "elapsedMs",
        "scanId",
        "scanMethod",
        "fallbackReason",
    ] {
        value.as_object_mut().unwrap().remove(key);
    }
    serde_json::to_vec(&(
        value,
        cache.index.iter().collect::<BTreeMap<_, _>>(),
        cache.file_details.rows.iter().collect::<BTreeMap<_, _>>(),
    ))
    .unwrap()
}
fn delta(path: &Path, recursive: bool) -> fsevents::Delta {
    let mut d = fsevents::Delta {
        dirty_dirs: BTreeSet::new(),
        dirty_subtrees: BTreeSet::new(),
        latest_event_id: 42,
    };
    if recursive {
        d.dirty_subtrees.insert(path.to_owned());
    } else {
        d.dirty_dirs.insert(path.to_owned());
    }
    d
}
#[test]
fn directory_deltas_match_forced_full_measurements_and_file_history() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let dir = root.join("a");
    let sibling = root.join("sibling");
    fs::create_dir_all(dir.join("unrelated/deep/leaf")).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let file = dir.join("data");
    let (run, mut tree, mut cache) = full(root);
    let mut check = |path: &Path, recursive: bool| {
        cache = tree
            .patch(&run, &delta(path, recursive), cache.clone())
            .expect("incremental patch");
        let (_, _, oracle) = full(root);
        assert_eq!(
            String::from_utf8(comparable(&cache)).unwrap(),
            String::from_utf8(comparable(&oracle)).unwrap()
        );
    };
    fs::write(&file, vec![1; 4097]).unwrap();
    check(&dir, false);
    fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(&vec![2; 65536])
        .unwrap();
    check(&dir, false);
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(19)
        .unwrap();
    check(&dir, false);
    let alias = sibling.join("alias");
    fs::hard_link(&file, &alias).unwrap();
    check(&sibling, false);
    fs::remove_file(&file).unwrap();
    check(&dir, false);
    fs::remove_file(alias).unwrap();
    check(&sibling, false);
    let new = dir.join("new");
    fs::create_dir_all(new.join("grandchild")).unwrap();
    fs::write(new.join("grandchild/one"), b"hello").unwrap();
    check(&dir, false);
    let renamed = dir.join("renamed");
    fs::rename(&new, &renamed).unwrap();
    check(&dir, false);
    fs::rename(&renamed, root.join("old")).unwrap();
    fs::create_dir(&renamed).unwrap();
    fs::write(renamed.join("two"), vec![1; 32768]).unwrap();
    check(root, true);
    fs::remove_dir_all(&renamed).unwrap();
    check(&dir, false);
    fs::create_dir_all(dir.join("swap/previous")).unwrap();
    check(&dir, false);
    fs::create_dir_all(dir.join("incoming/next")).unwrap();
    fs::remove_dir_all(dir.join("swap")).unwrap();
    fs::rename(dir.join("incoming"), dir.join("swap")).unwrap();
    check(&dir, false);
    fs::write(dir.join("swap/next/nested"), vec![1; 8192]).unwrap();
    check(&dir, true);
    fs::remove_dir_all(dir.join("swap")).unwrap();
    check(&dir, false);
}
#[test]
fn owner_rename_recharges_unchanged_sibling() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    for name in ["a", "b", "z"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("a/data"), vec![5; 16384]).unwrap();
    fs::hard_link(root.join("a/data"), root.join("b/data")).unwrap();
    let (run, mut tree, cache) = full(root);
    fs::rename(root.join("a/data"), root.join("z/data")).unwrap();
    let mut event = delta(&root.join("a"), false);
    event.dirty_dirs.insert(root.join("z"));
    let next = tree.patch(&run, &event, cache).unwrap();
    let (_, _, forced) = full(root);
    assert!(comparable(&next) == comparable(&forced));
}

#[test]
fn volume_mismatch_wrap_and_generation_mismatch_are_rejected() {
    let mut tree = CompactTree::default();
    tree.meta.volume_uuids = vec![(17, "original".into())];
    tree.meta.fsevent_id = 91;
    assert!(compatible(&tree, &tree.meta.volume_uuids, 91).is_ok());
    assert!(compatible(&tree, &[(17, "replacement".into())], 93).is_err());
    assert!(compatible(&tree, &tree.meta.volume_uuids, 90).is_err());
    tree.meta.index_policy_version = INDEX_POLICY_VERSION;
    assert!(!matches_scope(&tree.meta, &[], false, "new-scan"));
    assert!(!matches_scope(&tree.meta, &[], true, ""));
}
#[test]
fn directory_view_survives_dropped_projection_and_codec_roundtrip() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let deep = root.join("a/b/c/d/e/f");
    fs::create_dir_all(deep.join("x/y/z")).unwrap();
    fs::write(deep.join("x/y/z/file"), vec![1; 12345]).unwrap();
    let (run, tree, cache) = full(root);
    let path = root.join("test.tree.cubt");
    tree.save(&path, 64 * MIB).unwrap();
    let reopened = CompactTree::load(&path).unwrap();
    assert_eq!(reopened.meta.scan_id, cache.snapshot.scan_id);
    run.index.lock().unwrap().clear();
    *run.compact.tree.lock().unwrap() = Some(Arc::new(reopened));
    let layer = view(&run, &deep).unwrap().unwrap();
    assert!(layer.view_detail_complete);
    assert_eq!(layer.scanned_files, 1);
    assert_eq!(layer.scanned_directories, 4);
    assert_eq!(layer.logical_bytes, 12345);
    assert!(layer
        .entries
        .iter()
        .any(|row| row.path == string(&deep.join("x"))));
}
#[test]
fn treemap_is_independent_of_bounded_index_admission_order() {
    let f = Fixture::new();
    let root = &f.0;
    let parent = root.join("branch");
    let child = parent.join("nested");
    fs::create_dir_all(child.join("leaf")).unwrap();
    fs::write(child.join("leaf/data"), vec![1; 65536]).unwrap();
    let (run, mut tree, mut cache) = full(root);
    cache.snapshot.entries.retain(|r| r.path == string(root));
    cache.index.clear();
    let expected = tree.projection(&Links::new(&tree), &cache.snapshot);
    assert_eq!(expected.len(), 3);
    let patched = tree.patch(&run, &delta(&child, false), cache).unwrap();
    assert_eq!(
        serde_json::to_value(patched.snapshot.treemap_entries).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn tree_and_current_snapshot_share_eviction_protection() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let current = root.join("active.json");
    let tree = current.with_extension("tree.cubt");
    for path in [&current, &tree, &root.join("old.tree.cubt")] {
        fs::write(path, vec![0; 8192]).unwrap();
    }
    assert_eq!(cache_files(root, false).unwrap().len(), 3);
    trim_cache_directory(root, Some(&current), 64 * MIB, 2).unwrap();
    assert!(tree.exists() && current.exists());
    assert!(!root.join("old.tree.cubt").exists());
}

fn paired(root: &Path, mutate: impl FnOnce() -> fsevents::Delta) -> (Arc<Run>, Arc<Run>) {
    let _guard = crate::macdisk::tests::CACHE_TEST_LOCK.lock().unwrap();
    let key = cache_key(&[root.to_owned()], true);
    let make_run = |suffix: &str| {
        let mut run = fixture_run(root);
        Arc::get_mut(&mut run).unwrap().managed = true;
        let id = format!("delta-{}-{}-{suffix}", std::process::id(), now_ms());
        run.snapshot.lock().unwrap().scan_id = id.clone();
        let mut reg = registry().lock().unwrap();
        reg.active = Some(id.clone());
        reg.runs.insert(id, run.clone());
        run
    };
    let old_active = registry().lock().unwrap().active.clone();
    let path = cache_file(&key).unwrap();
    let tree_path = path.with_extension("tree.cubt");
    let start = Instant::now();
    let first = make_run("first");
    scan(
        first.clone(),
        vec![root.to_owned()],
        scan_workers(),
        &key,
        true,
    );
    finish_run(&key, &first);
    let cold = start.elapsed();
    assert!(
        tree_path.is_file(),
        "{:?}",
        first.snapshot.lock().unwrap().issues
    );
    let delta = mutate();
    let changed = !delta.dirty_dirs.is_empty();
    let start = Instant::now();
    let next = make_run("next");
    let cache = read_reopened_cache_at(&path, &key, false).unwrap().value;
    let tree = Arc::unwrap_or_clone(previous_tree(&path, &cache.snapshot.scan_id).unwrap());
    let aliases = tree.meta.hardlink_aliases.len();
    apply_delta(&next, tree, cache, delta).unwrap();
    finish_run(&key, &next);
    let elapsed = start.elapsed();
    let s = next.snapshot.lock().unwrap().clone();
    assert!(!s.history_save_failed);
    assert_eq!(s.scan_method, "incremental");
    assert_eq!(s.freshness, "verified");
    let saved = read_cache_at(&path, &key, false).unwrap();
    let old = read_cache_at(&previous_cache_file(&key).unwrap(), &key, false).unwrap();
    assert_eq!(
        CompactTree::load(&tree_path).unwrap().meta.scan_id,
        s.scan_id
    );
    assert_eq!(saved.snapshot.scan_id, s.scan_id);
    if !changed {
        assert!(next.lazy_index.get().is_some());
        assert!(ensure_resident_index(&next));
        assert_eq!(next.index.lock().unwrap().len(), old.index.len());
        assert!(
            comparable(&saved) == comparable(&old),
            "unchanged cache differs from baseline"
        );
    } else {
        let (_, _, forced) = full(root);
        assert_eq!(saved.file_details.rows.len() as u64, s.scanned_files);
        assert!(
            comparable(&saved) == comparable(&forced),
            "patched cache differs from full oracle"
        );
    }
    eprintln!("Injected delta only, including publication: cold={cold:?} delta={elapsed:?} ratio={:.2} files={} dirs={} aliases={} CUBT={} CUBC={}",cold.as_secs_f64()/elapsed.as_secs_f64(),s.scanned_files,s.scanned_directories,aliases,fs::metadata(&tree_path).unwrap().len(),fs::metadata(&path).unwrap().len());
    let mut reg = registry().lock().unwrap();
    reg.runs.remove(&old.snapshot.scan_id);
    reg.runs.remove(&s.scan_id);
    reg.active = old_active;
    for file in [path, tree_path, previous_cache_file(&key).unwrap()] {
        let _ = fs::remove_file(file);
    }
    (first, next)
}

#[test]
fn replacement_tree_requires_space_for_both_allocations() {
    let f = Fixture::new();
    let (run, tree, _) = full(&f.0);
    let path = f.0.join("current.json");
    let companion = path.with_extension("tree.cubt");
    fs::write(&companion, vec![1; 65536]).unwrap();
    *run.compact.tree.lock().unwrap() = Some(Arc::new(tree));
    let occupied = cache_allocated_bytes(&cache_files(&f.0, false).unwrap());
    assert!(occupied > 8192);
    run.compact.persist(&path, occupied + 8192);
    assert!(!companion.exists(), "insufficient room for replacement");
    run.compact.persist(&path, occupied + 8192);
    assert!(CompactTree::load(&companion).is_some());
}

#[test]
fn changed_delta_keeps_deep_views_on_their_own_generation() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("files/sub")).unwrap();
    fs::write(f.0.join("files/sub/data"), vec![1; 3000]).unwrap();
    let (old, new) = paired(&f.0, || {
        fs::write(f.0.join("files/sub/data"), vec![1; 9000]).unwrap();
        delta(&f.0.join("files/sub"), false)
    });
    // No files remain in cache. Each retained run must supply its own rows.
    for (source, bytes) in [(old, 3000), (new, 9000)] {
        let layer = view(&source, &f.0.join("files/sub")).unwrap().unwrap();
        assert!(layer.view_detail_complete);
        assert_eq!(layer.logical_bytes, bytes);
    }
}

#[test]
fn no_change_republishes_both_generations_and_preserves_history() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("files/sub")).unwrap();
    fs::write(f.0.join("files/sub/data"), vec![1; 9000]).unwrap();
    paired(&f.0, || fsevents::Delta {
        dirty_dirs: BTreeSet::new(),
        dirty_subtrees: BTreeSet::new(),
        latest_event_id: 42,
    });
}

#[cfg(all(feature = "benchmark", target_os = "macos"))]
#[test]
#[ignore = "release developer benchmark for machines without access to fseventsd"]
fn injected_delta_benchmark() {
    paired(Path::new("/Applications"), || fsevents::Delta {
        dirty_dirs: BTreeSet::new(),
        dirty_subtrees: BTreeSet::new(),
        latest_event_id: 42,
    });
    // A short path keeps every file in the existing 8 MiB history
    // allowance so parity includes all 20,000 per-file records.
    let root = PathBuf::from(format!(
        "/private/tmp/cublet-{}-{}",
        std::process::id(),
        now_ms()
    ));
    fs::create_dir(&root).unwrap();
    let f = Fixture(root);
    for group in 0..200 {
        let dir = f.0.join(group.to_string());
        fs::create_dir(&dir).unwrap();
        for file in 0..100 {
            fs::write(dir.join(file.to_string()), b"baseline-data\n").unwrap();
        }
    }
    paired(&f.0, || {
        let dir = f.0.join("0");
        for file in 0..10 {
            fs::OpenOptions::new()
                .append(true)
                .open(dir.join(file.to_string()))
                .unwrap()
                .write_all(b"changed\n")
                .unwrap();
        }
        delta(&dir, false)
    });
}

#[test]
fn third_link_resize_updates_owner_outside_the_event_batch() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    for name in ["a", "b", "z"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    let owner = root.join("a/data");
    let third = root.join("z/data");
    fs::write(&owner, b"short").unwrap();
    fs::hard_link(&owner, root.join("b/data")).unwrap();
    let (run, mut tree, cache) = full(root);

    fs::hard_link(&owner, &third).unwrap();
    fs::write(&third, vec![9; 131_073]).unwrap();
    let next = tree
        .patch(&run, &delta(&root.join("z"), false), cache)
        .unwrap();
    let (_, _, forced) = full(root);
    assert_eq!(tree.meta.hardlink_aliases.len(), 3);
    assert!(tree
        .meta
        .hardlink_aliases
        .iter()
        .all(|a| a.links == 3 && a.logical == 131_073));
    assert!(comparable(&next) == comparable(&forced));
}

#[test]
fn recursive_event_with_different_spelling_rewalks_resolved_ancestor() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let deep = root.join("parent/Actual/deep");
    fs::create_dir_all(&deep).unwrap();
    let (run, mut tree, cache) = full(root);

    fs::write(deep.join("new"), b"nested change").unwrap();
    let event = delta(&root.join("parent/ACTUAL"), true);
    let next = tree.patch(&run, &event, cache).unwrap();
    let (_, _, forced) = full(root);
    assert_eq!(next.snapshot.scanned_files, 1);
    assert!(comparable(&next) == comparable(&forced));
}

#[test]
fn new_name_with_replaced_unreported_alias_requires_full_scan() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    for name in ["a", "b", "z"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    let owner = root.join("a/data");
    let replaced = root.join("b/data");
    fs::write(&owner, b"short").unwrap();
    fs::hard_link(&owner, &replaced).unwrap();
    let (run, mut tree, cache) = full(root);

    // Same size and link count as before, but one old name now has a different inode.
    fs::hard_link(&owner, root.join("z/data")).unwrap();
    fs::remove_file(&replaced).unwrap();
    fs::write(&replaced, b"short").unwrap();
    assert!(tree
        .patch(&run, &delta(&root.join("z"), false), cache)
        .is_none());
}
