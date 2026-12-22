//! The metadata lives below the agent directory, outside the snapshot LRU.
//! Readers can open the last published generation without waiting on a lock.
use super::{macdisk, record_boundary};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub(super) type Map = BTreeMap<PathBuf, u64>;
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const FILE: &str = "boundaries.json";

pub(super) fn directory() -> io::Result<PathBuf> {
    macdisk::agent_scan_directory()
        .map(|p| p.join("cleanup-freshness"))
        .ok_or_else(|| io::Error::other("Cannot locate agent scan directory"))
}

fn check_directory(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::other("Invalid cleanup boundary directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) fn read(dir: &Path) -> io::Result<Map> {
    check_directory(dir)?;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(FILE))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_BYTES {
        return Err(io::Error::other("Invalid cleanup boundary file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    let map: Map = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if bytes.len() as u64 > MAX_BYTES
        || map.is_empty()
        || map.len() > 64
        || map.iter().any(|(p, t)| {
            !p.is_absolute()
                || p.components().any(|c| c == std::path::Component::ParentDir)
                || *t == 0
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid cleanup boundaries",
        ));
    }
    Ok(map)
}

pub(super) fn publish(dir: &Path, changes: &Map) -> io::Result<()> {
    // All processes merge under the same exclusive lock. Never hold the
    // in-memory boundary mutex across this potentially contended operation.
    check_directory(dir)?;
    let _lock = macdisk::cache_process_lock_at(dir, false)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("Missing boundary lock"))?;
    let mut merged = match read(dir) {
        Ok(map) => map,
        // A subsequent successful cleanup can repair a damaged JSON document
        // only by invalidating every snapshot predating this publication.
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            Map::from([(PathBuf::from("/"), crate::agent_scan::now_ms())])
        }
        Err(e) => return Err(e),
    };
    for (path, at) in changes {
        record_boundary(&mut merged, path.clone(), *at);
    }
    let bytes = serde_json::to_vec(&merged)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("Cleanup boundary size limit exceeded"));
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        "boundaries-{}-{}-{}.tmp",
        std::process::id(),
        crate::agent_scan::now_ms(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, dir.join(FILE))?;
        fs::File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

#[test]
fn concurrent_publications_merge_and_overflow_remains_conservative() {
    let dir = directory()
        .unwrap()
        .with_file_name("boundary-publication-test");
    std::thread::scope(|workers| {
        for index in 1..=8 {
            let dir = &dir;
            workers.spawn(move || {
                publish(
                    dir,
                    &Map::from([(PathBuf::from(format!("/fixture/{index}")), index)]),
                )
                .unwrap();
            });
        }
    });
    assert_eq!(read(&dir).unwrap().len(), 8);
    let changes = (9..=65)
        .map(|i| (PathBuf::from(format!("/fixture/{i}")), i))
        .collect();
    publish(&dir, &changes).unwrap();
    let merged = read(&dir).unwrap();
    assert!(merged.len() <= 64);
    let global = merged[Path::new("/")];
    for i in 1..=65 {
        let local = merged
            .get(Path::new(&format!("/fixture/{i}")))
            .copied()
            .unwrap_or(0);
        assert!(global.max(local) >= i);
    }
    fs::write(dir.join(FILE), b"{").unwrap();
    assert!(read(&dir).is_err());
    publish(&dir, &Map::from([(PathBuf::from("/other"), 1)])).unwrap();
    assert!(read(&dir).unwrap()[Path::new("/")] >= 65);
    fs::remove_dir_all(dir).unwrap();
}
