//! CUBD v1. A verified table indexes independently checksummed stored blocks.
//! The cursor is deliberately absent. Only the immutable CUBT body binds them.
use super::*;
use codec::Sha256Hasher as Sha;
use std::io::{Read, Seek, SeekFrom, Write};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_RAW: usize = 64 * 1024 * 1024;
const HEADER: usize = 76;
const ROW: usize = 96;

#[derive(Clone)]
pub(super) struct Binding {
    path: PathBuf,
    digest: [u8; 32],
    table_hash: [u8; 32],
    // Equal aggregate bytes do not prove equal names. Invalidate on every
    // successful edit, replacement or removal, including same-size renames.
    pub(super) clean: HashSet<Key>,
}

struct Record {
    stamp: Stamp,
    offset: u64,
    len: u32,
    raw: u32,
    flags: u32,
    hash: [u8; 32],
}

struct Reader {
    file: fs::File,
    table_hash: [u8; 32],
    records: BTreeMap<Key, Record>,
}

fn take<const N: usize>(src: &mut &[u8]) -> Option<[u8; N]> {
    let (n, rest) = src.split_first_chunk()?;
    *src = rest;
    Some(*n)
}
fn u32le(src: &mut &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(take(src)?))
}
fn u64le(src: &mut &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(take(src)?))
}

impl Reader {
    fn open(path: &Path, digest: [u8; 32]) -> Option<Self> {
        let mut file = open_cache_file(path)?;
        let len = file.metadata().ok()?.len();
        if len > MAX_BYTES as u64 {
            return None;
        }
        let mut header = [0; HEADER];
        file.read_exact(&mut header).ok()?;
        let mut h = header.as_slice();
        if take::<4>(&mut h)? != *b"CUBD" || u32le(&mut h)? != 1 || take::<32>(&mut h)? != digest {
            return None;
        }
        let count = u32le(&mut h)? as usize;
        if count == 0 || count > MAX_FILES / MIN_FILES as usize {
            return None;
        }
        let table_hash = take::<32>(&mut h)?;
        let mut table = vec![0; count * ROW];
        file.read_exact(&mut table).ok()?;
        if Sha::digest(&table) != table_hash {
            return None;
        }
        let mut records = BTreeMap::new();
        let mut next = (HEADER + table.len()) as u64;
        let mut files = 0usize;
        for mut row in table.chunks_exact(ROW) {
            let key = (u64le(&mut row)?, u64le(&mut row)?);
            let stamp = Stamp {
                files: u32le(&mut row)?,
                alloc: u64le(&mut row)?,
                logical: u64le(&mut row)?,
                own: u64le(&mut row)?,
            };
            let r = Record {
                stamp,
                offset: u64le(&mut row)?,
                len: u32le(&mut row)?,
                raw: u32le(&mut row)?,
                flags: u32le(&mut row)?,
                hash: take(&mut row)?,
            };
            files = files.checked_add(stamp.files as usize)?;
            if stamp.files < MIN_FILES
                || files > MAX_FILES
                || stamp.own > stamp.alloc
                || r.offset != next
                || r.len == 0
                || r.len > r.raw
                || r.raw as usize > MAX_RAW
                || r.raw < stamp.files * 19
                || r.flags != u32::from(r.len != r.raw)
            {
                return None;
            }
            next += u64::from(r.len);
            if next > len || records.insert(key, r).is_some() {
                return None;
            }
        }
        (next == len).then_some(Self {
            file,
            table_hash,
            records,
        })
    }

    fn block(&mut self, key: Key, stamp: Stamp) -> Option<(Vec<u8>, u32)> {
        let r = self.records.get(&key)?;
        if r.stamp != stamp {
            return None;
        }
        self.file.seek(SeekFrom::Start(r.offset)).ok()?;
        let mut bytes = vec![0; r.len as usize];
        self.file.read_exact(&mut bytes).ok()?;
        (Sha::digest(&bytes) == r.hash).then_some((bytes, r.raw))
    }
}

impl Binding {
    fn reader(&self) -> Option<Reader> {
        let reader = Reader::open(&self.path, self.digest)?;
        (reader.table_hash == self.table_hash).then_some(reader)
    }

    pub(super) fn load(&self, key: Key, stamp: Stamp) -> Option<DenseDir> {
        if !self.clean.contains(&key) {
            return None;
        }
        let (mut block, raw) = {
            let _lock = cache_storage_lock().lock().ok()?;
            self.reader()?.block(key, stamp)?
        };
        if block.len() != raw as usize {
            #[cfg(not(target_os = "macos"))]
            return None;
            #[cfg(target_os = "macos")]
            {
                use codec::lz4;
                let mut decoded = vec![0; raw as usize];
                let mut scratch = vec![0; lz4::decode_scratch_size()];
                if lz4::decode(&mut decoded, &block, &mut scratch) != decoded.len() {
                    return None;
                }
                block = decoded;
            }
        }
        let mut data = block.as_slice();
        let mut spellings = dense::Spellings::default();
        let mut entries = HashMap::with_capacity(stamp.files as usize);
        for _ in 0..stamp.files {
            let len = u16::from_le_bytes(take(&mut data)?) as usize;
            let (name, rest) = data.split_at_checked(len)?;
            data = rest;
            let sizes = (u64le(&mut data)?, u64le(&mut data)?);
            spellings.add(name);
            if !valid_name(name) || entries.insert(Box::from(name), sizes).is_some() {
                return None;
            }
        }
        let dir = DenseDir {
            dev: key.0,
            ino: key.1,
            direct_files: stamp.files,
            direct_alloc: stamp.alloc,
            direct_logical: stamp.logical,
            own_alloc: stamp.own,
            spellings,
            entries,
        };
        (data.is_empty() && dir.verified(key, stamp)).then_some(dir)
    }
}

fn encode(dir: &DenseDir) -> Option<(Vec<u8>, u32)> {
    let mut raw = Vec::with_capacity(dir.entries.len() * 32);
    for (name, (a, l)) in &dir.entries {
        let len = u16::try_from(name.len()).ok()?;
        if raw.len() + 18 + name.len() > MAX_RAW || !valid_name(name) {
            return None;
        }
        raw.extend_from_slice(&len.to_le_bytes());
        raw.extend_from_slice(name);
        raw.extend_from_slice(&a.to_le_bytes());
        raw.extend_from_slice(&l.to_le_bytes());
    }
    let len = raw.len() as u32;
    #[cfg(target_os = "macos")]
    {
        use codec::lz4;
        let mut output = vec![0; raw.len().min(MAX_BYTES)];
        let mut scratch = vec![0; lz4::encode_scratch_size()];
        let size = lz4::encode(&mut output, &raw, &mut scratch);
        if size > 0 && size < raw.len() {
            output.truncate(size);
            return Some((output, len));
        }
    }
    Some((raw, len))
}

impl CompactTree {
    fn dense_candidates(&self) -> impl Iterator<Item = (Key, Stamp)> + '_ {
        self.dirs
            .iter()
            .filter(|d| d.alive && d.direct_files >= MIN_FILES)
            .map(|d| ((self.devices[d.dev_idx as usize], d.ino), Stamp::from(*d)))
    }

    pub(in crate::macdisk::compact_tree) fn attach_dense(&mut self, tree_path: &Path) {
        let Some(&digest) = self.meta.body_digest.get() else {
            return;
        };
        let path = tree_path.with_extension("").with_extension("dense.cubd");
        let Some(reader) = Reader::open(&path, digest) else {
            return;
        };
        let mut ledger = DenseDirLedger::default();
        // get_verified checks the row stamp against the resolved live CUBT
        // directory on first use. No second pass over millions of CUBT rows.
        for (key, record) in reader.records {
            ledger.put(key, Entry::Lazy(record.stamp));
        }
        ledger.source = Mutex::new(Some(Binding {
            path,
            digest,
            table_hash: reader.table_hash,
            clean: ledger.dirs.keys().copied().collect(),
        }));
        self.meta.dense_dirs = ledger;
    }

    // Caller serializes admission and publication with cache_storage_lock.
    pub(in crate::macdisk::compact_tree) fn persist_dense(
        &self,
        path: &Path,
        budget: u64,
    ) -> Option<()> {
        let digest = *self.meta.body_digest.get()?;
        let ledger = &self.meta.dense_dirs;
        if ledger.dirs.is_empty() {
            return None;
        }
        let mut files = cache_files(path.parent()?, false).ok()?;
        files.retain(|f| f.path != path);
        let available = budget.checked_sub(cache_allocated_bytes(&files) + 64 * 1024)?;
        let cap = available.min(MAX_BYTES as u64) as usize;
        if cap <= HEADER + ROW {
            return None;
        }
        let mut source = ledger.source.lock().ok()?;
        let mut previous = source.as_ref().and_then(Binding::reader);
        let mut candidates: Vec<_> = self
            .dense_candidates()
            .filter_map(|(key, stamp)| {
                let entry = ledger.dirs.get(&key)?;
                (entry.stamp() == stamp).then_some((key, stamp, entry))
            })
            .collect();
        candidates.sort_unstable_by_key(|(_, s, _)| std::cmp::Reverse(s.files));
        let mut clean = HashSet::new();
        let mut rows = Vec::new();
        let mut payload = Vec::new();
        for (key, stamp, entry) in candidates {
            if clean.contains(&key) {
                continue;
            }
            let carried = previous.as_mut().and_then(|reader| {
                if !source.as_ref()?.clean.contains(&key) {
                    return None;
                }
                reader.block(key, stamp)
            });
            let Some((bytes, raw)) = carried.or_else(|| match entry {
                Entry::Ready(dir) => encode(dir),
                Entry::Lazy(_) => None,
            }) else {
                continue;
            };
            if HEADER + ROW * (rows.len() + 1) + payload.len() + bytes.len() > cap {
                continue;
            }
            clean.insert(key);
            let len = bytes.len() as u32;
            rows.push((
                key,
                Record {
                    stamp,
                    offset: payload.len() as u64,
                    len,
                    raw,
                    flags: u32::from(len != raw),
                    hash: Sha::digest(&bytes),
                },
            ));
            payload.extend_from_slice(&bytes);
        }
        drop(previous);
        if rows.is_empty() {
            return None;
        }
        let count = rows.len() as u32;
        let start = (HEADER + ROW * rows.len()) as u64;
        let mut table = Vec::with_capacity(ROW * rows.len());
        for ((dev, ino), r) in rows {
            table.extend_from_slice(&dev.to_le_bytes());
            table.extend_from_slice(&ino.to_le_bytes());
            table.extend_from_slice(&r.stamp.files.to_le_bytes());
            for n in [
                r.stamp.alloc,
                r.stamp.logical,
                r.stamp.own,
                start + r.offset,
            ] {
                table.extend_from_slice(&n.to_le_bytes());
            }
            for n in [r.len, r.raw, r.flags] {
                table.extend_from_slice(&n.to_le_bytes());
            }
            table.extend_from_slice(&r.hash);
        }
        let table_hash = Sha::digest(&table);
        let needed = start + payload.len() as u64;
        // The superseded optional file is no longer bound to the published
        // tree. Release it before allocating its successor on a tight budget.
        let _ = fs::remove_file(path);
        let used = cache_allocated_bytes(&cache_files(path.parent()?, false).ok()?);
        if used + needed + 64 * 1024 > budget {
            return None;
        }
        let (temp, mut file) = codec::create_temp(path).ok()?;
        let written = (|| -> std::io::Result<()> {
            file.write_all(b"CUBD")?;
            file.write_all(&1u32.to_le_bytes())?;
            file.write_all(&digest)?;
            file.write_all(&count.to_le_bytes())?;
            file.write_all(&table_hash)?;
            file.write_all(&table)?;
            file.write_all(&payload)?;
            file.sync_all()?;
            fs::rename(&temp, path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(temp);
            return None;
        }
        *source = Some(Binding {
            path: path.to_owned(),
            digest,
            table_hash,
            clean,
        });
        Some(())
    }
}
