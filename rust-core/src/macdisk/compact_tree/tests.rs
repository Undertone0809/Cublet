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

#[test]
fn directory_hint_limit_counts_only_utf8_matches_in_scope() {
    use std::os::unix::ffi::OsStrExt;

    let mut tree = CompactTree::default();
    let fixture = Fixture::new();
    let meta = InventoryMeta::read(&fixture.0).unwrap();
    let other = tree
        .add_dir(Path::new("/Users/fixture-other"), &meta, ROOT)
        .unwrap();
    for n in 0..257 {
        let repo = tree
            .add_dir(Path::new(&format!("repo-{n}")), &meta, other)
            .unwrap();
        tree.add_dir(Path::new("target"), &meta, repo).unwrap();
    }
    let scope = Path::new("/Users/fixture");
    let home = tree.add_dir(scope, &meta, ROOT).unwrap();
    let invalid = tree
        .add_dir(Path::new(OsStr::from_bytes(b"repo-\xff")), &meta, home)
        .unwrap();
    tree.add_dir(Path::new("target"), &meta, invalid).unwrap();
    let project = tree.add_dir(Path::new("project"), &meta, home).unwrap();
    tree.add_dir(Path::new("target"), &meta, project).unwrap();
    for limit in [1, 256] {
        assert_eq!(
            directory_hints(&tree, scope, &["target"], 12, limit),
            vec![(0, scope.join("project/target"))]
        );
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
        dirty_files: BTreeMap::new(),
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
fn desktop_seed_beats_orphaned_agent_json_and_only_older_agent_trees() {
    let f = Fixture::new();
    let root = f.0.join("scope");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("data"), b"desktop").unwrap();
    let (_, tree, cache) = full(&root);
    let desktop = f.0.join("disk-scans/cache.json");
    let agent = f.0.join("agent-disk-scans/cache.json");
    drop(cache_process_lock_at(desktop.parent().unwrap(), false).unwrap());
    fs::create_dir(agent.parent().unwrap()).unwrap();
    let bytes = bounded_cache_bytes(&cache, MAX_CACHE_FILE_BYTES).unwrap();
    fs::write(&desktop, &bytes).unwrap();
    let mut stale = cache.clone();
    stale.snapshot.scan_id = "old-agent".into();
    stale.snapshot.updated_at_ms -= 1;
    fs::write(
        &agent,
        bounded_cache_bytes(&stale, MAX_CACHE_FILE_BYTES).unwrap(),
    )
    .unwrap();
    let local = read_reopened_cache_at(&agent, &cache.key, false).unwrap();
    let prefer =
        |snapshot: &DiskScan| desktop_seed_at(&desktop, &cache.key, Some((&agent, snapshot)));
    assert!(prefer(&local.value.snapshot).is_none());
    let cubt = desktop.with_extension("tree.cubt");
    tree.save(&cubt, 64 * MIB).unwrap();
    let modified = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    let before = (modified(&desktop), modified(&cubt));
    let seed = prefer(&local.value.snapshot).unwrap();
    assert_eq!(seed.cache.snapshot.scan_id, cache.snapshot.scan_id);
    assert_eq!(
        CompactTree::load(&cubt).unwrap().meta.scan_id,
        cache.snapshot.scan_id
    );
    drop(seed);
    let mut newer = cache.snapshot.clone();
    newer.updated_at_ms += 1;
    assert!(prefer(&newer).is_some(), "no agent tree");
    fs::copy(&cubt, agent.with_extension("tree.cubt")).unwrap();
    assert!(prefer(&local.value.snapshot).is_some());
    assert!(prefer(&cache.snapshot).is_none(), "equal timestamps");
    assert!(prefer(&newer).is_none(), "newer agent tree");
    assert_eq!((modified(&desktop), modified(&cubt)), before);
    assert_eq!(fs::read(desktop).unwrap(), bytes);
}

#[test]
fn desktop_seed_patches_without_an_agent_predecessor_even_on_empty_delta() {
    let f = Fixture::new();
    let root = &f.0;
    fs::write(root.join("data"), [0u8; 512]).unwrap();
    let key = cache_key(std::slice::from_ref(root), true);
    let first = fixture_run(root);
    scan(
        first.clone(),
        vec![root.clone()],
        scan_workers(),
        &key,
        true,
    );
    let tree = first.compact.tree.lock().unwrap().clone().unwrap();
    let cache = Cache {
        version: CACHE_VERSION,
        key: key.clone(),
        snapshot: first.snapshot.lock().unwrap().clone(),
        index: first.index.lock().unwrap().clone(),
        index_complete: first.index_complete.load(Ordering::Relaxed),
        file_details: first.file_details.lock().unwrap().clone(),
    };
    assert!(!cache_file(&key).unwrap().exists());
    for changed in [false, true] {
        let mut event = delta(root, false);
        if changed {
            fs::write(root.join("new"), [0u8; 2048]).unwrap();
        } else {
            event.dirty_dirs.clear();
        }
        let run = fixture_run(root);
        apply_delta(&run, tree.clone(), cache.clone(), event, true).unwrap();
        assert!(run.compact.unchanged_from.lock().unwrap().is_none());
        assert!(!run.compact.details_pending.load(Ordering::Acquire));
        let snapshot = run.snapshot.lock().unwrap();
        assert_eq!(snapshot.scan_method, "incremental");
        assert_eq!(snapshot.logical_bytes, if changed { 2560 } else { 512 });
    }
}

#[test]
fn eof_closes_admission_and_only_joins_completed_publications() {
    let f = Fixture::new();
    let running = fixture_run(&f.0);
    let completed = fixture_run(&f.0);
    completed.snapshot.lock().unwrap().status = "complete".into();
    let mut registry = Registry::default();
    registry.active = Some("active".into());
    registry.focused = Some("focused".into());
    registry.runs.insert("active".into(), running.clone());
    registry.runs.insert("focused".into(), completed.clone());
    let pending = registry.begin_shutdown();
    assert!(registry.shutting_down);
    let keys: Vec<_> = pending
        .iter()
        .filter_map(|run| shutdown_publication_key(run))
        .collect();
    assert_eq!(keys, [cache_key(std::slice::from_ref(&f.0), true)]);
    assert!(running.cancelled.load(Ordering::Acquire));
    assert!(!completed.cancelled.load(Ordering::Acquire));
}

#[test]
fn rejected_background_patch_keeps_memory_only_predecessor_navigable() {
    let _guard = crate::macdisk::tests::CACHE_TEST_LOCK.lock().unwrap();
    let f = Fixture::new();
    let deep = f.0.join("a/b/c/d/e");
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("leaf"), b"before").unwrap();
    let (old, mut tree, mut cache) = full(&f.0);
    let id = format!("memory-predecessor-{}", now_ms());
    tree.meta.scan_id = id.clone();
    cache.snapshot.scan_id = id.clone();
    old.snapshot.lock().unwrap().scan_id = id.clone();
    old.index.lock().unwrap().clear();
    old.finalized.store(true, Ordering::Release);
    old.compact.memory_only.store(true, Ordering::Release);
    *old.compact.tree.lock().unwrap() = Some(Arc::new(tree));
    let saved = {
        let mut reg = registry().lock().unwrap();
        let saved = std::mem::take(&mut *reg);
        reg.runs.insert(id.clone(), old.clone());
        saved
    };
    let fill = |reg: &mut Registry| {
        for i in reg.runs.len()..MAX_RESIDENT_RUNS {
            reg.runs.insert(format!("filler-{i}"), fixture_run(&f.0));
        }
    };
    // No companion or projection exists to reconstruct this deep view.
    let path = f.0.join("unpublished.json");
    fs::write(deep.join("leaf"), b"mutated after publication").unwrap();
    for cancel in [false, true] {
        let mut next = fixture_run(&f.0);
        Arc::get_mut(&mut next).unwrap().compact.background = Some(id.clone());
        let attempt = format!("{id}-attempt");
        next.snapshot.lock().unwrap().scan_id = attempt.clone();
        {
            let mut reg = registry().lock().unwrap();
            fill(&mut reg);
            reg.reserve_run_slot(None, Some((&cache.snapshot.roots, true)))
                .unwrap();
            reg.active = Some(attempt.clone());
            reg.runs.insert(attempt.clone(), next.clone());
            // Another scope can be opened while the silent patch runs.
            fill(&mut reg);
            reg.reserve_run_slot(None, None).unwrap();
            assert!(reg.runs.contains_key(&id) && reg.runs.contains_key(&attempt));
            assert!(reg.runs.len() < MAX_RESIDENT_RUNS);
        }
        let tree = previous_tree(&path, &id).unwrap();
        let mut event = delta(&deep, false);
        if cancel {
            next.cancelled.store(true, Ordering::Release);
            event.dirty_dirs.clear();
        } else {
            event.dirty_dirs.insert(f.0.join("../outside"));
        }
        assert!(apply_delta(&next, tree, cache.clone(), event, false).is_err());
        finish_run(&cache.key, &next);
        assert!(old.compact.memory_only.load(Ordering::Acquire));
        assert!(old.compact.has_tree());
        let view = get_disk_scan_view(id.clone(), string(&deep)).unwrap();
        assert!(view.view_detail_complete);
        assert_eq!(view.logical_bytes, 6);
        assert_eq!(view.scanned_files, 1);
    }
    *registry().lock().unwrap() = saved;
}

#[test]
fn dense_only_refresh_enforces_smaller_file_history_budget() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let (_, mut tree, mut cache) = full(&f.0);
    let mut run = fixture_run(&f.0);
    Arc::get_mut(&mut run).unwrap().file_detail_limit_mib = 64;
    for i in 0..26_000 {
        assert!(cache
            .file_details
            .retain(Path::new(&format!("/history/{i}")), 0, 0, 512));
    }
    let (rows, bytes) = FileDetails::limits(64);
    assert!(cache.file_details.rows.len() > rows && cache.file_details.bytes > bytes);
    fs::write(dir.join("small-500"), b"edited").unwrap();
    let mut event = delta(&dir, false);
    event.dirty_dirs.clear();
    event
        .dirty_files
        .insert(dir, BTreeSet::from(["small-500".into()]));
    let next = tree.patch(&run, &event, cache).unwrap();
    assert_eq!(run.compact.trace.test_count("dense_dirs"), 1);
    assert!(!next.file_details.rows.is_empty());
    assert!(next.file_details.rows.len() <= rows && next.file_details.bytes <= bytes);
    assert_eq!(
        next.file_details.bytes,
        next.file_details
            .rows
            .keys()
            .map(|path| FileDetails::cost(Path::new(path)))
            .sum::<usize>()
    );
}

#[test]
fn parallel_layers_share_one_dense_capture_budget_before_merge() {
    let f = Fixture::new();
    let dirs: Vec<_> = (0..4).map(|i| f.0.join(format!("dir-{i}"))).collect();
    for (i, dir) in dirs.iter().enumerate() {
        fs::create_dir(dir).unwrap();
        for n in 0..dense::MIN_FILES + i as u32 {
            fs::write(dir.join(n.to_string()), []).unwrap();
        }
    }
    let (run, tree, _) = full(&f.0);
    let scratch = fixture_run(&f.0);
    scratch.compact.recording.store(true, Ordering::Relaxed);
    let largest = dense::MIN_FILES as usize + 3;
    scratch.compact.captured_dense.lock().unwrap().cap_for_test = Some(largest);
    let budget = ScanBudget::acquire(1, 4, &run.cancelled).unwrap().unwrap();
    let links = Links::new(&tree);
    let jobs = dirs
        .into_iter()
        .map(|path| (links.find(&tree, &path).unwrap(), path, true))
        .collect::<Vec<_>>();
    let layers = tree.scan_batch(&run, &scratch, &budget, &jobs).unwrap();
    assert_eq!(layers.len(), jobs.len());
    assert_eq!(
        scratch
            .compact
            .captured_dense
            .lock()
            .unwrap()
            .captured_files(),
        largest
    );
    for (i, layer) in layers.iter().enumerate() {
        assert_eq!(layer.direct.direct_files, dense::MIN_FILES + i as u32);
    }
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
    let tree = previous_tree(&path, &cache.snapshot.scan_id).unwrap();
    let aliases = tree.meta.hardlink_aliases.len();
    apply_delta(&next, tree, cache, delta, false).unwrap();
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
fn companion_trims_490_mib_of_stale_snapshots_and_survives_later_pressure() {
    let _guard = crate::macdisk::tests::CACHE_TEST_LOCK.lock().unwrap();
    let f = Fixture::new();
    let (run, mut tree, cache) = full(&f.0);
    let current = f.0.join("current.json");
    let previous = current.with_extension("previous.json");
    let companion = current.with_extension("tree.cubt");
    // Independent files (APFS can clone these) count separately in st_blocks.
    // Sparse files or hard links would not exercise the allocation budget.
    let write_mib = |path: &Path, size: usize| {
        let mut file = fs::File::create(path).unwrap();
        let mut block = vec![0; MIB as usize];
        block[..4].copy_from_slice(b"CUBC");
        for _ in 0..size {
            file.write_all(&block).unwrap();
        }
        file.sync_all().unwrap();
    };
    let stale = f.0.join("stale-0.json");
    write_mib(&stale, 49);
    for n in 1..10 {
        fs::copy(&stale, f.0.join(format!("stale-{n}.json"))).unwrap();
    }
    let usage = || cache_allocated_bytes(&cache_files(&f.0, false).unwrap());
    assert_eq!(usage(), 490 * MIB);
    write_mib(&current, 20);
    write_mib(&previous, 1);
    // Simulate a large, poorly compressible name arena in the remaining MiB.
    let mut state = 1u64;
    for _ in 0..(2 * MIB / 8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        tree.name_arena.extend_from_slice(&state.to_le_bytes());
    }
    *run.compact.tree.lock().unwrap() = Some(Arc::new(tree));
    run.compact.persist(&current, 512 * MIB);
    assert_eq!(
        CompactTree::load(&companion).unwrap().meta.scan_id,
        cache.snapshot.scan_id
    );
    assert!(current.exists() && previous.exists());
    assert!(usage() <= 512 * MIB);
    assert_eq!(cache_files(&f.0, false).unwrap().len(), 12);
    // Old companion mtime alone must not cause eviction of the active pair.
    fs::File::open(&companion)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    trim_cache_directory(&f.0, None, 256 * MIB, usize::MAX).unwrap();
    assert!(usage() <= 256 * MIB);
    assert!(current.exists() && companion.exists());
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
        dirty_files: BTreeMap::new(),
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
        dirty_files: BTreeMap::new(),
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

#[test]
fn parallel_external_lstat_checks_one_name_per_inode_and_repairs_quiet_changes() {
    let fixture = Fixture::new();
    let root = fixture.0.join("inside");
    let outside = fixture.0.join("outside");
    fs::create_dir_all(root.join("other")).unwrap();
    fs::create_dir(&outside).unwrap();
    for i in 0..257 {
        let name = format!("file-{i}");
        let external = outside.join(&name);
        fs::write(&external, b"original").unwrap();
        fs::hard_link(&external, root.join(&name)).unwrap();
        fs::hard_link(&external, root.join("other").join(&name)).unwrap();
    }
    let (run, tree, cache) = full(&root);
    let path = fixture.0.join("links.tree.cubt");
    tree.save(&path, 64 * MIB).unwrap();
    let mut tree = CompactTree::load(&path).unwrap();
    assert_eq!(tree.meta.hardlink_aliases.len(), 514);
    assert_eq!(tree.external_count(), 257);
    assert!(tree.changed_external_links().is_empty());
    fs::write(outside.join("file-256"), vec![1; 65537]).unwrap();
    fs::remove_file(outside.join("file-0")).unwrap();
    assert_eq!(tree.changed_external_links().len(), 2);
    let mut quiet = delta(&root, false);
    quiet.dirty_dirs.clear();
    let patched = tree.patch(&run, &quiet, cache).unwrap();
    assert_eq!(tree.external_count(), 256);
    assert!(tree.changed_external_links().is_empty());
    let (_, _, forced) = full(&root);
    assert!(comparable(&patched) == comparable(&forced));
}

#[test]
fn nonrecursive_removal_rechecks_nested_hardlinks_and_remaps_compacted_parents() {
    let fixture = Fixture::new();
    let root = &fixture.0;
    let deleted = root.join("a/nested");
    let survivor = root.join("b");
    fs::create_dir_all(&deleted).unwrap();
    fs::create_dir(&survivor).unwrap();
    fs::write(deleted.join("file"), vec![3; 16384]).unwrap();
    fs::hard_link(deleted.join("file"), survivor.join("file")).unwrap();
    fs::write(survivor.join("another"), b"test").unwrap();
    fs::hard_link(survivor.join("another"), survivor.join("copy")).unwrap();
    let (run, mut tree, cache) = full(root);
    fs::remove_dir_all(root.join("a")).unwrap();
    let patched = tree.patch(&run, &delta(root, false), cache).unwrap();
    let (_, _, forced) = full(root);
    assert!(comparable(&patched) == comparable(&forced));
    tree.restore_alias_parents().unwrap();
    fs::write(survivor.join("copy"), vec![5; 8192]).unwrap();
    let patched = tree.patch(&run, &delta(&survivor, false), patched).unwrap();
    let (_, _, forced) = full(root);
    assert!(comparable(&patched) == comparable(&forced));
}

#[test]
fn parallel_directory_and_subtree_deltas_match_forced_full() {
    let f = Fixture::new();
    let dirs = (0..12).map(|i| f.0.join(i.to_string())).collect::<Vec<_>>();
    for dir in &dirs {
        fs::create_dir_all(dir.join("old/leaf")).unwrap();
        fs::write(dir.join("old/leaf/data"), b"old").unwrap();
    }
    let (run, mut tree, cache) = full(&f.0);
    let mut events = delta(&dirs[0], false);
    for (i, dir) in dirs.iter().enumerate() {
        fs::rename(dir.join("old"), dir.join("new")).unwrap();
        fs::write(dir.join("new/leaf/data"), vec![4; 8192 + i]).unwrap();
        if i % 2 == 0 {
            events.dirty_dirs.insert(dir.clone());
        } else {
            events.dirty_subtrees.insert(dir.clone());
        }
    }
    fs::hard_link(dirs[0].join("new/leaf/data"), dirs[11].join("alias")).unwrap();
    let patched = tree.patch(&run, &events, cache).unwrap();
    let (_, _, forced) = full(&f.0);
    assert!(comparable(&patched) == comparable(&forced));
}

#[test]
fn support_only_delta_updates_rollup_without_reparsing_installed_bundle() {
    let home = home().unwrap();
    let name = format!(
        "com.example.patch-support-{}-{}",
        std::process::id(),
        now_ms()
    );
    let f = Fixture(home.join("Library/Application Support").join(&name));
    fs::create_dir_all(f.0.join("nested")).unwrap();
    let (run, mut tree, mut cache) = full(&f.0);
    // This installed candidate has a cached bundle ID but no on-disk plist.
    // Calling bundle_id during the support refresh would erase its identity.
    cache.snapshot.applications.push(DiskApplication {
        path: string(&home.join("Applications/TestSupportOnly.app")),
        name: "TestSupportOnly".into(),
        bundle_id: Some(name.clone()),
        bundle_bytes: 123,
        support_bytes: cache.snapshot.allocated_bytes,
        associated_paths: vec![string(&f.0)],
    });
    fs::write(f.0.join("nested/data"), vec![9; 32768]).unwrap();
    let patched = tree
        .patch(&run, &delta(&f.0.join("nested"), false), cache)
        .unwrap();
    let app = &patched.snapshot.applications[0];
    assert_eq!(app.bundle_id, Some(name));
    assert_eq!(app.associated_paths, vec![string(&f.0)]);
    assert_eq!(app.bundle_bytes, 123);
    assert_eq!(app.support_bytes, full(&f.0).2.snapshot.allocated_bytes);
}

fn memory_only_scope(path: &Path, id: &str) -> Arc<Run> {
    fs::create_dir_all(path).unwrap();
    let (mut run, mut tree, _) = full(path);
    tree.meta.scan_id = id.into();
    Arc::get_mut(&mut run).unwrap().compact.background = Some("source".into());
    run.snapshot.lock().unwrap().scan_id = id.into();
    run.compact.memory_only.store(true, Ordering::Release);
    run.finalized.store(true, Ordering::Release);
    *run.compact.tree.lock().unwrap() = Some(Arc::new(tree));
    run
}

#[test]
fn foreground_memory_hits_reopen_the_watcher_on_scope_switch() {
    let _guard = crate::macdisk::tests::CACHE_TEST_LOCK.lock().unwrap();
    let root = Fixture(home().unwrap().join(format!("reopen-{}", now_ms())));
    let mut scopes = Vec::new();
    for name in ["A", "B"] {
        let path = root.0.join(name);
        let id = format!("live-{name}");
        let run = memory_only_scope(&path, &id);
        scopes.push((path, id, run));
    }
    let saved = {
        let mut reg = registry().lock().unwrap();
        let saved = std::mem::take(&mut *reg);
        for (_, id, run) in &scopes {
            reg.runs.insert(id.clone(), run.clone());
        }
        saved
    };
    for lookup in [false, true] {
        for (path, id, _) in [&scopes[0], &scopes[1], &scopes[0]] {
            let before = registry().lock().unwrap().reopen_sequence;
            let hit = if lookup {
                get_cached_disk_scan(Some(string(path)), true, None)
                    .unwrap()
                    .unwrap()
            } else {
                start_disk_scan_with_options(Some(string(path)), false, true).unwrap()
            };
            assert!(hit.cache_hit);
            assert_eq!(&hit.scan_id, id);
            assert!(
                registry().lock().unwrap().reopen_sequence > before,
                "missing reopen for {id}"
            );
        }
    }
    *registry().lock().unwrap() = saved;
}

#[cfg(target_os = "macos")]
#[test]
fn latest_foreground_watcher_installs_after_background_completion() {
    // The auto-sync scheduler is process-global and starts once. Exercise
    // the real install path without leaving a watcher in the test harness.
    const CHILD: &str = "CUBLET_WATCHER_HANDOFF_TEST";
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let root = Fixture(home().unwrap().join("watcher-handoff"));
    let make = |name: &str, id: &str| memory_only_scope(&root.0.join(name), id);
    let a = make("A", "foreground");
    let c = make("C", "superseded");
    let b = make("B", "source");
    let native = fsevents::current_event_id() != 0 && volumes(&[root.0.join("A")]).is_some();
    watch::enable_background_watcher();
    let assert_installed = |id: &str, name: &str| {
        let status = serde_json::to_value(watch_status()).unwrap();
        assert_eq!(status["scanId"], id);
        assert_eq!(status["roots"][0], string(&root.0.join(name)));
        assert_eq!(status["lastScanMethod"], "cached");
        assert_eq!(status["watching"], native);
        assert_eq!(watch::still_watching(id), native);
    };
    if !native {
        eprintln!("Native stream unavailable; checking watch installation metadata only");
    }
    for cancelled in [true, false] {
        let update = make("B", "auto-sync");
        update.finalized.store(false, Ordering::Release);
        update.snapshot.lock().unwrap().status = "running".into();
        {
            let mut reg = registry().lock().unwrap();
            reg.runs.insert("source".into(), b.clone());
            reg.runs.insert("foreground".into(), a.clone());
            reg.runs.insert("superseded".into(), c.clone());
            reg.runs.insert("auto-sync".into(), update.clone());
            reg.active = Some("auto-sync".into());
            watch::install(
                &b,
                b.compact.tree.lock().unwrap().as_ref().unwrap(),
                "cached",
            );
        }
        assert_installed("source", "B");
        get_cached_disk_scan(Some(string(&root.0.join("C"))), true, None)
            .unwrap()
            .unwrap();
        let hit =
            start_disk_scan_with_options(Some(string(&root.0.join("A"))), false, true).unwrap();
        assert!(hit.cache_hit);
        assert_eq!(hit.scan_id, "foreground");
        assert_eq!(
            registry().lock().unwrap().pending_reopen.as_deref(),
            Some("foreground")
        );
        assert_installed("source", "B");
        {
            let mut s = update.snapshot.lock().unwrap();
            s.status = if cancelled { "cancelled" } else { "complete" }.into();
            s.scan_method = "incremental".into();
        }
        finish_run(&cache_key(&[root.0.join("B")], true), &update);
        let deadline = Instant::now() + Duration::from_secs(5);
        while registry().lock().unwrap().pending_reopen.is_some() {
            assert!(
                Instant::now() < deadline,
                "foreground watcher never installed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_installed("foreground", "A");
        assert!(watch::watcher("auto-sync").is_none());
        assert!(watch::watcher("source").is_none());
        assert!(watch::watcher("superseded").is_none());
    }
    watch::retire("foreground");
}

#[test]
fn background_publishes_in_memory_and_preserves_only_the_pinned_day_anchor() {
    let _guard = crate::macdisk::tests::CACHE_TEST_LOCK.lock().unwrap();
    let f = Fixture(home().unwrap().join(format!("silent-{}", now_ms())));
    fs::create_dir(&f.0).unwrap();
    let root = &f.0;
    let roots = vec![root.clone()];
    let key = cache_key(&roots, true);
    let path = cache_file(&key).unwrap();
    let companion = path.with_extension("tree.cubt");
    let baseline = previous_cache_file(&key).unwrap();
    let active = registry().lock().unwrap().active.clone();
    let mut ids = vec![];
    let mut make = |source: Option<&str>| {
        let mut run = fixture_run(root);
        let new = Arc::get_mut(&mut run).unwrap();
        new.managed = true;
        new.compact.background = source.map(str::to_owned);
        let id = format!("silent-{}-{}", now_ms(), ids.len());
        ids.push(id.clone());
        new.snapshot.lock().unwrap().scan_id = id.clone();
        let mut reg = registry().lock().unwrap();
        reg.active = Some(id.clone());
        reg.runs.insert(id, run.clone());
        run
    };
    let file = root.join("data");
    fs::write(&file, b"seed").unwrap();
    let mut prior = make(None);
    scan(prior.clone(), roots.clone(), 2, &key, true);
    finish_run(&key, &prior);
    let mut flushed = None;
    let stamp = || {
        let mut files = cache_files(path.parent().unwrap(), false)
            .unwrap()
            .into_iter()
            .map(|f| (f.path, f.identity, f.bytes, f.modified))
            .collect::<Vec<_>>();
        files.sort();
        files
    };
    let before = stamp();
    let retained = || {
        stamp()
            .into_iter()
            .filter(|v| {
                v.0.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("retained-")
            })
            .collect::<Vec<_>>()
    };
    let archived = retained();
    let anchor = history::snapshot_id(&key, &prior.snapshot.lock().unwrap());
    let pinned = path.with_file_name(format!("retained-{anchor}.json"));
    for i in 1..=5 {
        let snapshot = prior.snapshot.lock().unwrap().clone();
        let silent = i != 5;
        let next = make(silent.then_some(&snapshot.scan_id));
        let mut event = delta(root, false);
        if silent && i >= 3 {
            // Simulate a five-minute-old predecessor without waiting.
            *prior.compact.last_flush.lock().unwrap() =
                Some(Instant::now() - publication::FLUSH_INTERVAL);
        }
        if silent {
            fs::write(&file, vec![3; i * 8192]).unwrap();
        } else {
            event.dirty_dirs.clear();
        }
        let header = Cache {
            snapshot,
            key: key.clone(),
            version: CACHE_VERSION,
            index: DirectoryIndex::new(),
            file_details: FileDetails::default(),
            index_complete: false,
        };
        let tree = previous_tree(&path, &header.snapshot.scan_id).unwrap();
        apply_delta(&next, tree, header, event, false).unwrap();
        assert!(prior.compact.has_tree());
        finish_run(&key, &next);
        assert!(prior.compact.tree.lock().unwrap().is_none());
        let id = next.snapshot.lock().unwrap().scan_id.clone();
        let cached = get_cached_disk_scan(Some(string(root)), true, None)
            .unwrap()
            .unwrap();
        assert_eq!(cached.scan_id, id);
        assert_eq!(cached.logical_bytes, (i.min(4) * 8192) as u64);
        assert!(!cached.history_save_failed);
        if i <= 2 {
            assert_eq!(stamp(), before);
            assert_eq!(
                registry()
                    .lock()
                    .unwrap()
                    .live_snapshot(&roots, true, true)
                    .unwrap()
                    .scan_id,
                id
            );
        } else {
            let current = read_cache_at(&path, &key, false).unwrap();
            assert_eq!(current.snapshot.scan_id, id);
            assert_eq!(
                current.file_details.rows[&string(&file)].1,
                (i.min(4) * 8192) as u64
            );
            assert_eq!(CompactTree::load(&companion).unwrap().meta.scan_id, id);
            if silent {
                assert!(!baseline.exists());
                assert!(pinned.exists());
                assert_eq!(retained().len(), archived.len() + 1);
                history::reset_memory();
                let comparison =
                    get_disk_scan_comparison_with_baseline(id.clone(), None, Some(anchor.clone()))
                        .unwrap();
                assert_eq!(comparison.status, "ready");
                assert_eq!(comparison.baseline_id.as_ref(), Some(&anchor));
                flushed = Some(id);
            } else {
                assert_eq!(
                    read_cache_at(&baseline, &key, false)
                        .unwrap()
                        .snapshot
                        .scan_id,
                    flushed.clone().unwrap()
                );
            }
        }
        prior = next;
    }
    let mut reg = registry().lock().unwrap();
    for id in ids {
        reg.runs.remove(&id);
    }
    reg.active = active;
    for p in [path, companion, baseline, pinned] {
        let _ = fs::remove_file(p);
    }
}

#[test]
fn quiet_reopen_shares_lazy_rows_and_recovers_evicted_companions() {
    let _guard = crate::macdisk::tests::CACHE_TEST_LOCK.lock().unwrap();
    let f = Fixture::new();
    let root = &f.0;
    let deep = root.join("a/b/c/d/e");
    fs::create_dir_all(&deep).unwrap();
    let file = deep.join("data");
    fs::write(&file, b"retained").unwrap();
    let key = cache_key(&[root.clone()], true);
    let path = cache_file(&key).unwrap();
    let companion = path.with_extension("tree.cubt");
    let active = registry().lock().unwrap().active.clone();
    let make = |id: &str| {
        let mut run = fixture_run(root);
        Arc::get_mut(&mut run).unwrap().managed = true;
        run.snapshot.lock().unwrap().scan_id = id.to_owned();
        let mut reg = registry().lock().unwrap();
        reg.active = Some(id.to_owned());
        reg.runs.insert(id.to_owned(), run.clone());
        run
    };
    let full = make("quiet-full");
    scan(full.clone(), vec![root.clone()], 2, &key, true);
    finish_run(&key, &full);
    let reopened =
        run_from_reopened_cache(read_reopened_cache_at(&path, &key, false).unwrap(), true);
    assert!(reopened.lazy_index.get().is_some());
    assert!(reopened.file_details.lock().unwrap().rows.is_empty());
    registry()
        .lock()
        .unwrap()
        .runs
        .insert("quiet-full".into(), reopened.clone());
    let mut prior = reopened.clone();
    for id in ["quiet-first", "quiet-second"] {
        let next = make(id);
        let cache = read_reopened_cache_at(&path, &key, false).unwrap().value;
        let tree = previous_tree(&path, &cache.snapshot.scan_id).unwrap();
        if id == "quiet-second" {
            fs::remove_file(&path).unwrap();
            fs::remove_file(&companion).unwrap();
        }
        let mut event = delta(root, false);
        event.dirty_dirs.clear();
        apply_delta(&next, tree, cache, event, false).unwrap();
        finish_run(&key, &next);
        assert!(!next.snapshot.lock().unwrap().history_save_failed);
        assert!(Arc::ptr_eq(
            &prior.index.lock().unwrap().rows,
            &next.index.lock().unwrap().rows
        ));
        assert_eq!(
            resident_snapshot_view(&reopened, &deep)
                .unwrap()
                .logical_bytes,
            8
        );
        let saved = read_cache_at(&path, &key, false).unwrap();
        assert_eq!(saved.snapshot.scan_id, id);
        assert_eq!(saved.file_details.rows[&string(&file)].1, 8);
        assert_eq!(CompactTree::load(&companion).unwrap().meta.scan_id, id);
        prior = next;
    }
    let mut reg = registry().lock().unwrap();
    for id in ["quiet-full", "quiet-first", "quiet-second"] {
        reg.runs.remove(id);
    }
    reg.active = active;
    for file in [path, companion, previous_cache_file(&key).unwrap()] {
        let _ = fs::remove_file(file);
    }
}

// Keep the sample reserve strictly above the small files edited below. Equal
// sizes at the cutoff are deliberately ambiguous and require re-enumeration.
fn dense_fixture() -> Fixture {
    let f = Fixture::new();
    let dir = f.0.join("dense");
    fs::create_dir(&dir).unwrap();
    let medium = vec![3; 32 * 1024];
    for i in 0..SAMPLE_RESERVE {
        fs::write(dir.join(format!("medium-{i}")), &medium).unwrap();
    }
    for i in SAMPLE_RESERVE..dense::MIN_FILES as usize + 8 {
        fs::write(dir.join(format!("small-{i}")), b"small").unwrap();
    }
    f
}

fn check_dense_change(
    run: &Run,
    tree: &mut CompactTree,
    cache: &mut Cache,
    dir: &Path,
    names: &[&str],
    fast: bool,
) {
    let mut event = delta(dir, false);
    event.dirty_dirs.clear();
    event.dirty_files.insert(
        dir.to_owned(),
        names.iter().map(std::ffi::OsString::from).collect(),
    );
    *cache = tree
        .patch(run, &event, cache.clone())
        .expect("incremental layer fallback");
    assert_eq!(
        run.compact.trace.test_count("dense_dirs"),
        usize::from(fast),
        "{names:?}"
    );
    assert_eq!(
        run.compact.trace.test_count("dense_files"),
        if fast { names.len() } else { 0 }
    );
    let (_, _, forced) = full(&tree.meta.roots[0]);
    assert_eq!(
        cache.file_details.bytes, forced.file_details.bytes,
        "{names:?}"
    );
    assert!(
        comparable(cache) == comparable(&forced),
        "delta differs from forced full for {names:?}"
    );
}

#[test]
fn dense_file_edits_use_named_stats_and_match_forced_full() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let (run, mut tree, mut cache) = full(&f.0);
    // CUBC does not serialize the in-memory file history admission cost.
    cache.file_details.bytes = 0;
    let mut check =
        |names: &[&str]| check_dense_change(&run, &mut tree, &mut cache, &dir, names, true);
    let file = dir.join("fresh");
    fs::write(&file, b"first").unwrap();
    check(&["fresh"]);
    fs::write(&file, b"later").unwrap();
    check(&["fresh"]);
    fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(&vec![7; 12 * 1024])
        .unwrap();
    check(&["fresh"]);
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
        .unwrap()
        .set_len(2)
        .unwrap();
    check(&["fresh"]);
    fs::rename(&file, dir.join("renamed-file")).unwrap();
    check(&["fresh", "renamed-file"]);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("renamed-file", dir.join("link")).unwrap();
        check(&["link"]);
    }
    fs::remove_file(dir.join("renamed-file")).unwrap();
    check(&["renamed-file"]);
    #[cfg(unix)]
    {
        fs::remove_file(dir.join("link")).unwrap();
        check(&["link"]);
    }
    let names = (0..24).map(|i| format!("burst-{i}")).collect::<Vec<_>>();
    for (i, name) in names.iter().enumerate() {
        fs::write(dir.join(name), vec![1; i + 1]).unwrap();
    }
    check(&names.iter().map(String::as_str).collect::<Vec<_>>());
}

#[test]
fn dense_structural_link_and_sample_changes_rescan_then_restore_eligibility() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let (run, mut tree, mut cache) = full(&f.0);
    let mut check =
        |name: &str, fast| check_dense_change(&run, &mut tree, &mut cache, &dir, &[name], fast);
    fs::create_dir(dir.join("new-subdir")).unwrap();
    fs::write(dir.join("new-subdir/data"), b"new").unwrap();
    check("new-subdir", false);
    fs::write(dir.join("probe"), b"eligible after layer scan").unwrap();
    check("probe", true);
    let replaced = format!("small-{SAMPLE_RESERVE}");
    fs::remove_file(dir.join(&replaced)).unwrap();
    fs::create_dir(dir.join(&replaced)).unwrap();
    check(&replaced, false);
    let growing = format!("small-{}", SAMPLE_RESERVE + 1);
    fs::write(dir.join(&growing), vec![8; 128 * 1024]).unwrap();
    check(&growing, false);
    let owner = format!("small-{}", SAMPLE_RESERVE + 2);
    fs::hard_link(dir.join(&owner), dir.join("alias")).unwrap();
    check("alias", false);
    fs::write(dir.join("probe"), b"hardlink blocks fast path").unwrap();
    check("probe", false);
    fs::remove_file(dir.join("alias")).unwrap();
    check("alias", false);
    fs::write(dir.join(&owner), b"back to one link").unwrap();
    check(&owner, true);
}

#[test]
fn dense_root_drops_and_recaptures_ledger_at_threshold() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let (run, mut tree, mut cache) = full(&dir);
    let mut check =
        |names: &[&str], fast| check_dense_change(&run, &mut tree, &mut cache, &dir, names, fast);
    let names = (SAMPLE_RESERVE..SAMPLE_RESERVE + 9)
        .map(|i| format!("small-{i}"))
        .collect::<Vec<_>>();
    for name in &names {
        fs::remove_file(dir.join(name)).unwrap();
    }
    check(&names.iter().map(String::as_str).collect::<Vec<_>>(), true);
    fs::write(dir.join("threshold"), b"back to 1024").unwrap();
    check(&["threshold"], false);
    fs::write(dir.join("threshold"), b"recaptured").unwrap();
    check(&["threshold"], true);
}

#[test]
fn dense_case_only_rename_does_not_charge_one_inode_twice() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let (run, mut tree, mut cache) = full(&f.0);
    let old = format!("small-{SAMPLE_RESERVE}");
    let new = old.to_uppercase();
    fs::rename(dir.join(&old), dir.join(&new)).unwrap();

    check_dense_change(&run, &mut tree, &mut cache, &dir, &[&old, &new], false);
}

#[test]
fn dense_excluded_child_requires_enumeration_until_the_gap_is_gone() {
    let f = dense_fixture();
    let dir = f.0.join("Library");
    fs::rename(f.0.join("dense"), &dir).unwrap();
    let excluded = dir.join("CloudStorage");
    fs::create_dir(&excluded).unwrap();
    let (run, mut tree, mut cache) = full(&f.0);
    let mut check =
        |name: &str, fast| check_dense_change(&run, &mut tree, &mut cache, &dir, &[name], fast);
    fs::write(dir.join("probe"), b"requires enumeration").unwrap();
    check("probe", false);
    fs::remove_dir(&excluded).unwrap();
    check("CloudStorage", false);
    fs::write(dir.join("probe"), b"eligible").unwrap();
    check("probe", true);
}

fn persist_ledger(run: &Run, tree: CompactTree, path: &Path, budget: u64) {
    *run.compact.tree.lock().unwrap() = Some(Arc::new(tree));
    run.compact.persist(path, budget);
    run.compact.tree.lock().unwrap().take();
}

#[test]
fn dense_cold_seek_cursor_and_incremental_carry_forward() {
    let f = dense_fixture();
    let a = f.0.join("dense");
    let b = f.0.join("other");
    fs::create_dir(&b).unwrap();
    for i in 0..dense::MIN_FILES {
        fs::write(b.join(format!("other-{i}")), b"other").unwrap();
    }
    let storage = Fixture::new();
    let path = storage.0.join("current.json");
    let body = path.with_extension("tree.cubt");
    let ledger = path.with_extension("dense.cubd");
    fs::write(&path, b"current").unwrap();
    let (run, tree, mut cache) = full(&f.0);
    persist_ledger(&run, tree, &path, 256 * MIB);
    let saved = fs::read(&ledger).unwrap();
    assert_eq!(&saved[..4], b"CUBD");
    assert!(saved.len() <= 16 * MIB as usize);
    let mut tree = CompactTree::load(&body).unwrap();
    assert_eq!(tree.meta.dense_dirs.lazy_count(), 2);
    assert_eq!(&saved[8..40], tree.meta.body_digest.get().unwrap());
    let old = std::mem::replace(&mut tree.meta.scan_id, "cursor-only".into());
    tree.meta.fsevent_id += 1;
    *run.compact.unchanged_from.lock().unwrap() = Some(old);
    fs::File::open(&ledger)
        .unwrap()
        .set_modified(UNIX_EPOCH)
        .unwrap();
    persist_ledger(&run, tree, &path, 256 * MIB);
    run.compact.unchanged_from.lock().unwrap().take();
    assert_eq!(
        fs::metadata(&ledger).unwrap().modified().unwrap(),
        UNIX_EPOCH
    );
    assert_eq!(fs::read(&ledger).unwrap(), saved);

    let mut tree = CompactTree::load(&body).unwrap();
    assert_eq!(tree.meta.scan_id, "cursor-only");
    assert_eq!(tree.meta.dense_dirs.lazy_count(), 2);
    fs::write(a.join("small-500"), vec![42; 8100]).unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &a, &["small-500"], true);
    assert_eq!(tree.meta.dense_dirs.lazy_count(), 1);
    persist_ledger(&run, tree, &path, 256 * MIB);
    let updated = fs::read(&ledger).unwrap();
    assert_ne!(saved[8..40], updated[8..40]);
    // The untouched second block moves when the first compressed length
    // changes. Its stored bytes, including its compression, must survive.
    let second = |bytes: &[u8]| {
        let row = &bytes[76 + 96..];
        let offset = u64::from_le_bytes(row[44..52].try_into().unwrap()) as usize;
        let len = u32::from_le_bytes(row[52..56].try_into().unwrap()) as usize;
        bytes[offset..offset + len].to_vec()
    };
    assert_eq!(second(&saved), second(&updated));
    let mut tree = CompactTree::load(&body).unwrap();
    assert_eq!(tree.meta.dense_dirs.lazy_count(), 2);
    fs::remove_file(a.join("small-500")).unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &a, &["small-500"], true);
    fs::write(b.join("other-5"), b"resized").unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &b, &["other-5"], true);
    assert_eq!(tree.meta.dense_dirs.lazy_count(), 0);
}

#[test]
fn dense_damaged_or_mismatched_companion_falls_back_to_layer() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let storage = Fixture::new();
    let path = storage.0.join("current.json");
    let body = path.with_extension("tree.cubt");
    let ledger = path.with_extension("dense.cubd");
    let (run, tree, cache) = full(&f.0);
    persist_ledger(&run, tree, &path, 256 * MIB);
    let saved = fs::read(&ledger).unwrap();
    fs::write(dir.join("small-500"), vec![42; 8100]).unwrap();
    for index in [8, 76, saved.len() - 1] {
        let mut bytes = saved.clone();
        bytes[index] ^= 1;
        fs::write(&ledger, &bytes).unwrap();
        let mut tree = CompactTree::load(&body).unwrap();
        assert_eq!(
            tree.meta.dense_dirs.lazy_count(),
            usize::from(index == saved.len() - 1)
        );
        let mut current = cache.clone();
        check_dense_change(&run, &mut tree, &mut current, &dir, &["small-500"], false);
        check_dense_change(&run, &mut tree, &mut current, &dir, &["small-500"], true);
    }
}

#[test]
fn dense_cache_pressure_keeps_active_ledger_until_only_the_tree_fits() {
    let f = dense_fixture();
    let storage = Fixture::new();
    let path = storage.0.join("current.json");
    let body = path.with_extension("tree.cubt");
    let ledger = path.with_extension("dense.cubd");
    fs::write(&path, b"current").unwrap();
    let (run, tree, _) = full(&f.0);
    persist_ledger(&run, tree.clone(), &path, 256 * MIB);
    let files = cache_files(&storage.0, false).unwrap();
    let usage = cache_allocated_bytes(&files);
    let dense_bytes = files.iter().find(|file| file.path == ledger).unwrap().bytes;
    let stale = storage.0.join("old.dense.cubd");
    fs::copy(&ledger, &stale).unwrap();
    trim_cache_directory(&storage.0, Some(&path), usage, usize::MAX).unwrap();
    assert!(!stale.exists() && ledger.exists());
    trim_cache_directory(&storage.0, Some(&path), usage - dense_bytes, usize::MAX).unwrap();
    assert!(!ledger.exists() && body.exists() && path.exists());

    // A fresh publish with room for CUBT and its reservation but no optional block.
    let limit =
        fs::metadata(&body).unwrap().len() + 64 * 1024 + allocated(&fs::metadata(&path).unwrap());
    fs::remove_file(&body).unwrap();
    persist_ledger(&run, tree, &path, limit);
    assert!(CompactTree::load(&body).is_some());
    assert!(!ledger.exists());
}

#[test]
fn dense_single_alternate_spelling_cannot_add_a_second_charge() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let (run, mut tree, mut cache) = full(&f.0);
    fs::rename(dir.join("small-500"), dir.join("Small-500")).unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &dir, &["Small-500"], false);
    fs::remove_file(dir.join("Small-500")).unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &dir, &["small-500"], false);
}

#[test]
fn file_event_under_alternate_parent_and_directory_case_rename() {
    let f = Fixture::new();
    let old = f.0.join("Data");
    let new = f.0.join("data");
    fs::create_dir_all(old.join("child")).unwrap();
    let (run, mut tree, mut cache) = full(&f.0);
    if new.exists() {
        fs::write(old.join("child/item"), b"nested").unwrap();
        check_dense_change(
            &run,
            &mut tree,
            &mut cache,
            &new.join("child"),
            &["item"],
            false,
        );
    }
    fs::rename(&old, &new).unwrap();
    let mut event = delta(&old, false);
    event.dirty_dirs.insert(new);
    let next = tree.patch(&run, &event, cache).unwrap();
    let (_, _, forced) = full(&f.0);
    assert!(comparable(&next) == comparable(&forced));
}

#[test]
fn dense_valid_checksums_cannot_override_cubt_totals() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let storage = Fixture::new();
    let path = storage.0.join("current.json");
    let body = path.with_extension("tree.cubt");
    let ledger = path.with_extension("dense.cubd");
    let (run, tree, mut cache) = full(&f.0);
    persist_ledger(&run, tree, &path, 256 * MIB);

    // Keep the stamp, checksums and entry count valid but introduce a one
    // byte logical error in a completely unrelated name in a raw v1 block.
    let mut bytes = fs::read(&ledger).unwrap();
    let row = 76;
    let start = row + 96;
    bytes.truncate(start);
    for item in fs::read_dir(&dir).unwrap() {
        let item = item.unwrap();
        let name = item.file_name();
        let meta = item.metadata().unwrap();
        bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(name.as_encoded_bytes());
        bytes.extend_from_slice(&allocated(&meta).to_le_bytes());
        let logical = meta.len() + u64::from(name == "small-510");
        bytes.extend_from_slice(&logical.to_le_bytes());
    }
    let len = ((bytes.len() - start) as u32).to_le_bytes();
    bytes[row + 52..row + 56].copy_from_slice(&len);
    bytes[row + 56..row + 60].copy_from_slice(&len);
    bytes[row + 60..row + 64].fill(0);
    let block_hash = codec::Sha256Hasher::digest(&bytes[start..]);
    bytes[row + 64..start].copy_from_slice(&block_hash);
    let table_hash = codec::Sha256Hasher::digest(&bytes[row..start]);
    bytes[44..76].copy_from_slice(&table_hash);
    fs::write(&ledger, bytes).unwrap();
    let mut tree = CompactTree::load(&body).unwrap();
    assert_eq!(tree.meta.dense_dirs.lazy_count(), 1);
    fs::write(dir.join("small-500"), b"changed").unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &dir, &["small-500"], false);
}

#[test]
fn dense_same_size_rename_replaces_clean_block_even_when_totals_match() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let storage = Fixture::new();
    let path = storage.0.join("current.json");
    let body = path.with_extension("tree.cubt");
    let (run, tree, mut cache) = full(&f.0);
    persist_ledger(&run, tree, &path, 256 * MIB);
    let mut tree = CompactTree::load(&body).unwrap();
    fs::rename(dir.join("small-500"), dir.join("small-new")).unwrap();
    check_dense_change(
        &run,
        &mut tree,
        &mut cache,
        &dir,
        &["small-500", "small-new"],
        true,
    );
    persist_ledger(&run, tree, &path, 256 * MIB);
    let mut tree = CompactTree::load(&body).unwrap();
    fs::remove_file(dir.join("small-new")).unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &dir, &["small-new"], true);
}

#[cfg(target_os = "macos")]
#[test]
fn dense_case_only_rename_with_only_old_name_reconciles_actual_spelling() {
    let f = dense_fixture();
    let dir = f.0.join("dense");
    let old = dir.join("Mixed.txt");
    let new = dir.join("mixed.txt");
    fs::write(&old, b"original").unwrap();
    if !new.exists() {
        eprintln!("case-insensitive lookup unavailable on this volume");
        return;
    }
    let (run, mut tree, mut cache) = full(&f.0);
    fs::rename(&old, &new).unwrap();
    assert!(old.exists(), "old spelling should still resolve on APFS");
    check_dense_change(&run, &mut tree, &mut cache, &dir, &["Mixed.txt"], false);
    assert!(!cache.file_details.rows.contains_key(&string(&old)));
    assert!(cache.file_details.rows.contains_key(&string(&new)));
    fs::write(&new, b"after layer reconciliation").unwrap();
    check_dense_change(&run, &mut tree, &mut cache, &dir, &["mixed.txt"], true);
}

#[test]
fn hardlink_sample_cutoff_breaks_ties_by_displayed_path_string() {
    // String order places '-' before '/'. Component order places the
    // shorter directory component "a" first and would evict the wrong row.
    let mut paths = (0..MAX_LARGE_FILES - 1)
        .map(|i| format!("/root/0-{i}"))
        .collect::<Vec<_>>();
    paths.push("/root/a/file".into());
    paths.push("/root/a-z/file".into());
    let mut tree = CompactTree::default();
    for (ino, path) in paths.iter().enumerate() {
        tree.meta.hardlink_aliases.push(Alias {
            parent: 0,
            path: path.into(),
            dev: 1,
            ino: ino as u64,
            alloc: 4096,
            logical: 123,
            links: 2,
            symlink: false,
        });
    }
    paths.sort();
    paths.truncate(MAX_LARGE_FILES);
    let sampled: Vec<_> = tree.samples().into_iter().map(|row| row.path).collect();
    assert_eq!(sampled, paths);
    assert_eq!(sampled.last().unwrap(), "/root/a-z/file");
}

#[cfg(target_os = "macos")]
#[test]
fn old_only_directory_case_rename_reconciles_each_component_against_full() {
    let f = Fixture::new();
    let old = f.0.join("parent/MixedDir");
    let new = f.0.join("parent/mixeddir");
    fs::create_dir_all(old.join("nested")).unwrap();
    fs::write(old.join("nested/file"), b"original").unwrap();
    if !new.exists() {
        eprintln!("case-insensitive lookup unavailable on this volume");
        return;
    }
    let (run, tree, cache) = full(&f.0);
    fs::rename(&old, &new).unwrap();
    assert!(old.exists(), "old spelling should still resolve on APFS");
    fs::write(new.join("nested/file"), b"after directory rename").unwrap();
    let (_, _, forced) = full(&f.0);
    for reported in [old.clone(), old.join("nested")] {
        let mut patched = tree.clone();
        let next = patched
            .patch(&run, &delta(&reported, false), cache.clone())
            .expect("old-only spelling should re-enumerate the parent");
        assert!(comparable(&next) == comparable(&forced), "{reported:?}");
        let links = Links::new(&patched);
        assert!(links.find(&patched, &old).is_none());
        assert!(links.find(&patched, &new.join("nested")).is_some());
    }
}
