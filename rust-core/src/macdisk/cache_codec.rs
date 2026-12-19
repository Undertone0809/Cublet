//! CUBC v4 keeps the JSON snapshot header independently readable from the
//! packed directory and historical file tables. Legacy JSON v3 is read-only.
//! The magic and LE version precede three LE length-prefixed sections. Both
//! tables start with a LE u32 row count, followed by UTF-8 strings and unsigned
//! varints. A directory row's flags preserve non-derived display fields.
use super::*;
use serde::de::DeserializeOwned;
use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom, Write};

const MAGIC: [u8; 4] = *b"CUBC";
const COUNT_BYTES: u64 = 4;
const MAX_DETAIL_ROWS: usize = 100_000;
const MAX_PACKED_PREFIX_BYTES: usize = 1024;

fn max_index_rows() -> usize {
    // Scanning inserts each source root directly; those rows do not consume
    // the index allowance used for retained descendant directories.
    cache_policy(DEFAULT_CACHE_LIMIT_MIB).index_rows + MAX_SNAPSHOT_ROOTS
}

#[derive(Serialize)]
struct HeaderRef<'a> {
    version: u32,
    navigation_index_seal: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    navigation_projection_omitted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    navigation_absence_v1: Option<&'a str>,
    key: &'a str,
    snapshot: &'a DiskScan,
    index_complete: bool,
}

#[derive(Deserialize)]
struct Header<'a> {
    version: u32,
    key: String,
    snapshot: DiskScan,
    index_complete: bool,
    // Absent in earlier unprojected v4 snapshots.
    #[serde(default)]
    navigation_index_seal: Option<String>,
    // Earlier sealed v4 snapshots always carried a projection, which can be
    // empty. A new compact header has a seal but needs the eager read path.
    #[serde(default)]
    navigation_projection_omitted: bool,
    // A malformed optional accelerator does not invalidate the snapshot.
    // Borrow it so callers that only need the header do not copy its bits.
    #[serde(default, borrow)]
    navigation_absence_v1: Option<&'a serde_json::value::RawValue>,
}

#[derive(PartialEq, Eq)]
struct Section {
    offset: u64,
    length: u64,
}

impl Section {
    fn after(&self) -> u64 {
        self.offset + self.length
    }

    #[cfg(test)]
    fn slice<'a>(&self, bytes: &'a [u8]) -> Option<&'a [u8]> {
        bytes.get(self.offset as usize..self.after() as usize)
    }

    fn read(&self, file: &mut fs::File) -> Option<Vec<u8>> {
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(self.length as usize).ok()?;
        file.take(self.length).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 == self.length).then_some(bytes)
    }
}

struct Sections {
    header: Section,
    index: Section,
    details: Section,
}

// Stable fast checksum of the serialized table, independent of std's hash
// implementation/seed. The app may update cache mtime solely for eviction
// recency. Such a touch cannot make unrelated directory data authoritative.
fn seal(bytes: &[u8]) -> u64 {
    const M: u64 = 0x8803_55f2_1e6d_1965;
    fn mix(word: u64) -> u64 {
        let word = (word ^ (word >> 23)).wrapping_mul(0x2127_599b_f432_5c37);
        word ^ (word >> 47)
    }
    let mut hash = (bytes.len() as u64).wrapping_mul(M);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        hash = (hash ^ mix(u64::from_le_bytes(chunk.try_into().unwrap()))).wrapping_mul(M);
    }
    let tail = chunks.remainder();
    if !tail.is_empty() {
        let mut word = [0; 8];
        word[..tail.len()].copy_from_slice(tail);
        hash = (hash ^ mix(u64::from_le_bytes(word))).wrapping_mul(M);
    }
    mix(hash)
}

fn parse_seal(encoded: &str) -> Option<u64> {
    (encoded.len() == 16).then(|| u64::from_str_radix(encoded, 16).ok())?
}

impl Header<'_> {
    fn check_index_seal(&self, bytes: &[u8]) -> Option<()> {
        if let Some(expected) = &self.navigation_index_seal {
            (seal(bytes) == parse_seal(expected)?).then_some(())?;
        }
        Some(())
    }
}

// A negative answer is proof of absence from the encoded directory rows.
// False positives only send a request through the ordinary resident loader.
struct NavigationAbsence(Vec<u8>);

impl NavigationAbsence {
    fn size(rows: usize) -> usize {
        (rows * 10).div_ceil(8).max(8)
    }

    fn positions(path: &str, bytes: usize) -> impl Iterator<Item = (usize, u8)> {
        let hash = seal(path.as_bytes());
        let start = hash as u32;
        let step = ((hash >> 32) as u32) | 1;
        (0..6).map(move |round| {
            let hash = start.wrapping_add(step.wrapping_mul(round));
            let bit = (u64::from(hash) * (bytes as u64 * 8) >> 32) as usize;
            (bit / 8, 1 << (bit % 8))
        })
    }

    fn insert(&mut self, path: &str) {
        for (byte, bit) in Self::positions(path, self.0.len()) {
            self.0[byte] |= bit;
        }
    }

    fn proves_absent(&self, path: &str) -> bool {
        Self::positions(path, self.0.len()).any(|(byte, bit)| self.0[byte] & bit == 0)
    }

    fn checksum(&self, index_seal: u64) -> u64 {
        // Bind the filter to the exact encoded index, not to its filename.
        seal(&self.0) ^ index_seal.rotate_left(17)
    }

    fn decode(encoded: &serde_json::value::RawValue, index_seal: u64) -> Option<Self> {
        let encoded = encoded.get().strip_prefix('"')?.strip_suffix('"')?;
        let (checksum, bits) = encoded.split_at_checked(16)?;
        if bits.len() % 2 != 0 || !(8..=Self::size(max_index_rows())).contains(&(bits.len() / 2)) {
            return None;
        }
        fn nibble(byte: u8) -> Option<u8> {
            match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                _ => None,
            }
        }
        let proof = Self(
            bits.as_bytes()
                .chunks_exact(2)
                .map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?))
                .collect::<Option<Vec<u8>>>()?,
        );
        (proof.checksum(index_seal) == parse_seal(checksum)?).then_some(proof)
    }

    fn write_hex(&self, out: &mut [u8], index_seal: u64) {
        const HEX: &[u8] = b"0123456789abcdef";
        for (pair, byte) in out.chunks_exact_mut(2).zip(
            self.checksum(index_seal)
                .to_be_bytes()
                .iter()
                .chain(&self.0),
        ) {
            pair[0] = HEX[(byte >> 4) as usize];
            pair[1] = HEX[(byte & 15) as usize];
        }
    }
}

#[derive(PartialEq, Eq)]
struct FileGeneration {
    length: u64,
    modified: SystemTime,
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

impl FileGeneration {
    fn from_metadata(metadata: &fs::Metadata) -> Option<Self> {
        if !metadata.is_file() || metadata.len() > MAX_CACHE_FILE_BYTES {
            return None;
        }
        Some(Self {
            length: metadata.len(),
            modified: metadata.modified().ok()?,
            device: metadata.dev(),
            inode: metadata.ino(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn matches(&self, path: &Path, file: &fs::File) -> Option<()> {
        let opened = Self::from_metadata(&file.metadata().ok()?)?;
        let linked = Self::from_metadata(&fs::symlink_metadata(path).ok()?)?;
        (self == &opened && self == &linked).then_some(())
    }

    fn same_inode(&self, other: &Self) -> bool {
        (self.device, self.inode, self.length) == (other.device, other.inode, other.length)
    }
}

/// A resident run keeps only a locator. Never hold an open cache allocation
/// across eviction or trust a successor at the same path to supply old rows.
pub(super) struct IndexLocator {
    path: PathBuf,
    generation: FileGeneration,
    index: Section,
    prefix: Option<String>,
    header_seal: u64,
    index_seal: u64,
    absence: Option<NavigationAbsence>,
}

impl IndexLocator {
    pub(super) fn proves_absent(&self, path: &str) -> bool {
        self.absence
            .as_ref()
            .is_some_and(|proof| proof.proves_absent(path))
    }

    pub(super) fn touch(&mut self) -> Option<()> {
        let file = open_cache_file(&self.path)?;
        self.generation.matches(&self.path, &file)?;
        file.set_modified(SystemTime::now()).ok()?;
        let after = FileGeneration::from_metadata(&file.metadata().ok()?)?;
        if self.generation.same_inode(&after) {
            self.generation = after;
        }
        Some(())
    }

    // The caller holds the namespace storage lock for the complete read.
    pub(super) fn read(&self) -> Option<DirectoryIndex> {
        let mut file = open_cache_file(&self.path)?;
        let before = FileGeneration::from_metadata(&file.metadata().ok()?)?;
        if !self.generation.same_inode(&before) {
            return None;
        }
        before.matches(&self.path, &file)?;
        if before != self.generation {
            // Explicit touches in other cooperating readers can change both
            // mtime and ctime. Validate the exact header and section in this
            // case. A ctime-only change is not an ordinary recency update.
            if before.modified == self.generation.modified || !is_binary(&mut file)? {
                return None;
            }
            let sections = sections(&mut file, before.length)?;
            if sections.index != self.index
                || seal(&sections.header.read(&mut file)?) != self.header_seal
            {
                return None;
            }
        }
        let bytes = self.index.read(&mut file)?;
        if seal(&bytes) != self.index_seal {
            return None;
        }
        let rows = decode_index(&bytes, self.prefix.as_deref())?;
        before.matches(&self.path, &file)?;
        Some(rows)
    }
}

fn read_u32(reader: &mut impl Read) -> Option<u32> {
    let mut word = [0; 4];
    reader.read_exact(&mut word).ok()?;
    Some(u32::from_le_bytes(word))
}

// After magic, inspect the remaining prefix and the two table lengths. A
// history listing seeks over the tables rather than reading their payloads.
fn sections(reader: &mut (impl Read + Seek), size: u64) -> Option<Sections> {
    if size > MAX_CACHE_FILE_BYTES || read_u32(reader)? != CACHE_VERSION {
        return None;
    }
    let header = Section {
        offset: 12,
        length: u64::from(read_u32(reader)?),
    };
    if header.after() + 4 > size {
        return None;
    }
    reader.seek(SeekFrom::Start(header.after())).ok()?;
    let index = Section {
        offset: header.after() + 4,
        length: u64::from(read_u32(reader)?),
    };
    if index.length < COUNT_BYTES || index.after() + 4 > size {
        return None;
    }
    reader.seek(SeekFrom::Start(index.after())).ok()?;
    let details = Section {
        offset: index.after() + 4,
        length: u64::from(read_u32(reader)?),
    };
    (details.length >= COUNT_BYTES && details.after() == size).then_some(Sections {
        header,
        index,
        details,
    })
}

fn is_binary(file: &mut fs::File) -> Option<bool> {
    let mut magic = [0; 4];
    file.read_exact(&mut magic).ok()?;
    Some(magic == MAGIC)
}

// The caller holds the cache namespace's storage lock. Use the same safe open
// as other cache readers (regular file, no symlinks where supported).
pub(super) fn read_header<T: DeserializeOwned>(path: &Path) -> Option<(u32, T)> {
    let mut file = open_cache_file(path)?;
    if is_binary(&mut file)? {
        let size = file.metadata().ok()?.len();
        let header = sections(&mut file, size)?.header.read(&mut file)?;
        Some((CACHE_VERSION, serde_json::from_slice(&header).ok()?))
    } else {
        // v3 put the payload in the same JSON object. Retain the legacy parser
        // and its syntax validation, but never construct its index here.
        let bytes = read_legacy(file)?;
        Some((LEGACY_CACHE_VERSION, serde_json::from_slice(&bytes).ok()?))
    }
}

fn read_legacy(mut file: fs::File) -> Option<Vec<u8>> {
    file.rewind().ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_CACHE_FILE_BYTES).then_some(bytes)
}

pub(super) fn read_cache(path: &Path, with_details: bool) -> Option<Cache> {
    let mut file = open_cache_file(path)?;
    if !is_binary(&mut file)? {
        return decode_legacy(&read_legacy(file)?);
    }
    let size = file.metadata().ok()?.len();
    let sections = sections(&mut file, size)?;
    let header_bytes = sections.header.read(&mut file)?;
    let header = decode_header(&header_bytes)?;
    let prefix = root_prefix(&header.snapshot.roots);
    let index_bytes = sections.index.read(&mut file)?;
    header.check_index_seal(&index_bytes)?;
    let index = decode_index(&index_bytes, prefix)?;
    let details = if with_details {
        decode_details(&sections.details.read(&mut file)?, prefix)?
    } else {
        FileDetails::default()
    };
    Some(cache(header, index, details))
}

// A reopened navigation index is lazy and deliberately excludes history.
// Load just that second table for the first patch of this exact generation.
pub(super) fn read_details(path: &Path, key: &str, id: &str) -> Option<FileDetails> {
    let mut file = open_cache_file(path)?;
    if !is_binary(&mut file)? {
        let cache = decode_legacy(&read_legacy(file)?)?;
        return (cache.key == key && cache.snapshot.scan_id == id).then_some(cache.file_details);
    }
    let size = file.metadata().ok()?.len();
    let parts = sections(&mut file, size)?;
    let bytes = parts.header.read(&mut file)?;
    let header = decode_header(&bytes)?;
    if header.key != key || header.snapshot.scan_id != id {
        return None;
    }
    decode_details(
        &parts.details.read(&mut file)?,
        root_prefix(&header.snapshot.roots),
    )
}

// Reopen a navigation snapshot without materializing either packed table.
// Compact and older unprojected headers need the index to reconstruct the
// missing projection, while legacy v3 still uses the original JSON reader.
pub(super) fn read_reopen(path: &Path) -> Option<(Cache, Option<IndexLocator>)> {
    let mut file = open_cache_file(path)?;
    if !is_binary(&mut file)? {
        return Some((decode_legacy(&read_legacy(file)?)?, None));
    }
    let generation = FileGeneration::from_metadata(&file.metadata().ok()?)?;
    let sections = sections(&mut file, generation.length)?;
    let header_bytes = sections.header.read(&mut file)?;
    let header = decode_header(&header_bytes)?;
    let prefix = root_prefix(&header.snapshot.roots);
    if let (false, Some(index_seal)) = (
        header.navigation_projection_omitted,
        header.navigation_index_seal.as_deref(),
    ) {
        if header.snapshot.treemap_entries.len() > MAX_TREEMAP_ROWS
            || header
                .snapshot
                .treemap_entries
                .iter()
                .map(entry_bytes)
                .sum::<usize>()
                > MAX_TREEMAP_BYTES
        {
            return None;
        }
        generation.matches(path, &file)?;
        let index_seal = parse_seal(index_seal)?;
        let locator = IndexLocator {
            path: path.to_owned(),
            generation,
            index: sections.index,
            prefix: prefix.map(str::to_owned),
            header_seal: seal(&header_bytes),
            index_seal,
            absence: header
                .navigation_absence_v1
                .and_then(|proof| NavigationAbsence::decode(proof, index_seal)),
        };
        return Some((
            cache(header, DirectoryIndex::new(), FileDetails::default()),
            Some(locator),
        ));
    }
    let index_bytes = sections.index.read(&mut file)?;
    header.check_index_seal(&index_bytes)?;
    let index = decode_index(&index_bytes, prefix)?;
    generation.matches(path, &file)?;
    Some((cache(header, index, FileDetails::default()), None))
}

fn decode_header(bytes: &[u8]) -> Option<Header<'_>> {
    let header = serde_json::from_slice::<Header>(bytes).ok()?;
    // Only the original v4 format permits an unsealed index. A current
    // compact marker or absence proof cannot downgrade it to that format.
    if header.navigation_index_seal.is_none()
        && (header.navigation_projection_omitted || header.navigation_absence_v1.is_some())
    {
        return None;
    }
    (header.version == CACHE_VERSION).then_some(header)
}

fn cache(header: Header<'_>, index: DirectoryIndex, file_details: FileDetails) -> Cache {
    Cache {
        version: header.version,
        key: header.key,
        snapshot: header.snapshot,
        index,
        index_complete: header.index_complete,
        file_details,
    }
}

fn decode_legacy(bytes: &[u8]) -> Option<Cache> {
    let value = serde_json::from_slice::<Cache>(bytes).ok()?;
    (value.version == LEGACY_CACHE_VERSION).then_some(value)
}

#[cfg(test)]
pub(super) fn decode_cache_bytes(bytes: &[u8]) -> Option<Cache> {
    if bytes.len() as u64 > MAX_CACHE_FILE_BYTES {
        return None;
    }
    if !bytes.starts_with(&MAGIC) {
        return decode_legacy(bytes);
    }
    let mut reader = std::io::Cursor::new(bytes);
    reader.set_position(4);
    let sections = sections(&mut reader, bytes.len() as u64)?;
    let header = decode_header(sections.header.slice(bytes)?)?;
    let prefix = root_prefix(&header.snapshot.roots);
    let index_bytes = sections.index.slice(bytes)?;
    header.check_index_seal(index_bytes)?;
    let index = decode_index(index_bytes, prefix)?;
    let details = decode_details(sections.details.slice(bytes)?, prefix)?;
    Some(cache(header, index, details))
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedBuffer {
    fn room(&self, len: usize) -> bool {
        len <= self.limit.saturating_sub(self.bytes.len())
    }

    fn section(&mut self, contents: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        let start = self.bytes.len();
        self.write_all(&[0; 4]).ok()?;
        contents(self)?;
        let len = u32::try_from(self.bytes.len() - (start + 4)).ok()?;
        self.bytes[start..start + 4].copy_from_slice(&len.to_le_bytes());
        Some(())
    }

    fn count(&mut self, count: usize) -> Option<()> {
        self.write_all(&u32::try_from(count).ok()?.to_le_bytes())
            .ok()
    }
}

impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !self.room(bytes.len()) {
            return Err(std::io::Error::other(
                "Disk snapshot exceeds its cache budget",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode(cache: &Cache, limit: u64, navigation_projection: bool) -> Option<Vec<u8>> {
    encode_tables(
        cache,
        &cache.index,
        &cache.file_details,
        limit,
        navigation_projection,
    )
}

pub(super) fn encode_tables(
    cache: &Cache,
    index: &DirectoryIndex,
    details: &FileDetails,
    limit: u64,
    navigation_projection: bool,
) -> Option<Vec<u8>> {
    if index.len() > max_index_rows() || details.rows.len() > MAX_DETAIL_ROWS {
        return None;
    }
    if navigation_projection && !cache.index_complete && cache.snapshot.status == "complete" {
        if let Some(bytes) = encode_with_projection(cache, index, details, limit, true, true) {
            return Some(bytes);
        }
    }
    // Optional negative lookup data must not displace the projection, index,
    // or historical details under the existing publication budget.
    encode_with_projection(cache, index, details, limit, navigation_projection, false)
}

fn encode_with_projection(
    cache: &Cache,
    index: &DirectoryIndex,
    details: &FileDetails,
    limit: u64,
    navigation_projection: bool,
    with_absence: bool,
) -> Option<Vec<u8>> {
    let mut buffer = BoundedBuffer {
        bytes: Vec::new(),
        limit: limit.min(MAX_CACHE_FILE_BYTES) as usize,
    };
    buffer.write_all(&MAGIC).ok()?;
    buffer.write_all(&CACHE_VERSION.to_le_bytes()).ok()?;
    let prefix = root_prefix(&cache.snapshot.roots);
    const SEAL_FIELD: &[u8] = b"\"navigation_index_seal\":\"";
    const ABSENCE_FIELD: &[u8] = b"\"navigation_absence_v1\":\"";
    const PLACEHOLDER: &str = "0000000000000000";
    let mut absence =
        with_absence.then(|| NavigationAbsence(vec![0; NavigationAbsence::size(index.len())]));
    let absence_placeholder = absence
        .as_ref()
        .map(|proof| "0".repeat(16 + proof.0.len() * 2));
    let header_start = buffer.bytes.len() + 4;
    buffer.section(|buffer| {
        serde_json::to_writer(
            buffer,
            &HeaderRef {
                version: CACHE_VERSION,
                navigation_index_seal: PLACEHOLDER,
                navigation_projection_omitted: (!navigation_projection).then_some(true),
                navigation_absence_v1: absence_placeholder.as_deref(),
                key: &cache.key,
                snapshot: &cache.snapshot,
                index_complete: cache.index_complete,
            },
        )
        .ok()
    })?;
    let header_end = buffer.bytes.len();
    buffer.section(|buffer| {
        buffer.count(index.len())?;
        let mut expanded = 0;
        for (key, row) in index {
            account_expanded_path(&mut expanded, key.len())?;
            IndexRow::new(key, row, prefix).write(buffer)?;
            if let Some(proof) = &mut absence {
                // Legacy entries need not use their displayed path as a key.
                proof.insert(&row.path);
            }
        }
        Some(())
    })?;
    let index_end = buffer.bytes.len();
    buffer.section(|buffer| {
        buffer.count(details.rows.len())?;
        let mut expanded = 0;
        for (path, &(bytes, logical)) in &details.rows {
            account_expanded_path(&mut expanded, path.len())?;
            let path = PackedPath::new(path, prefix);
            if !buffer.room(path.len() + var_len(bytes) + var_len(logical)) {
                return None;
            }
            path.write(&mut buffer.bytes);
            put_var(&mut buffer.bytes, bytes);
            put_var(&mut buffer.bytes, logical);
        }
        Some(())
    })?;
    // Patch the fixed-width field after the table is encoded, avoiding a
    // second packed table allocation or a second serialization pass.
    let index_seal = seal(&buffer.bytes[header_end + 4..index_end]);
    let field = |bytes: &[u8], name: &[u8]| {
        bytes[header_start..header_end]
            .windows(name.len())
            .position(|window| window == name)
            .map(|position| header_start + position + name.len())
    };
    let start = field(&buffer.bytes, SEAL_FIELD)?;
    buffer.bytes[start..start + PLACEHOLDER.len()]
        .copy_from_slice(format!("{index_seal:016x}").as_bytes());
    if let (Some(proof), Some(placeholder)) = (absence, absence_placeholder) {
        let start = field(&buffer.bytes, ABSENCE_FIELD)?;
        proof.write_hex(
            &mut buffer.bytes[start..start + placeholder.len()],
            index_seal,
        );
    }
    Some(buffer.bytes)
}

fn var_len(value: u64) -> usize {
    ((u64::BITS - value.leading_zeros()).max(1) as usize).div_ceil(7)
}

fn put_var(out: &mut Vec<u8>, mut value: u64) {
    while value > 0x7f {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_var(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = input.split_first()?;
        *input = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn string_len(value: &str) -> usize {
    var_len(value.len() as u64) + value.len()
}

fn put_string(out: &mut Vec<u8>, value: &str) {
    put_var(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

fn read_string<'a>(input: &mut &'a [u8]) -> Option<&'a str> {
    let len = read_var(input)?;
    read_utf8(input, len)
}

fn read_utf8<'a>(input: &mut &'a [u8], len: u64) -> Option<&'a str> {
    let len = usize::try_from(len).ok()?;
    let (value, rest) = input.split_at_checked(len)?;
    *input = rest;
    std::str::from_utf8(value).ok()
}

pub(super) fn root_prefix(roots: &[String]) -> Option<&str> {
    roots
        .first()
        .map(String::as_str)
        .filter(|root| (2..=MAX_PACKED_PREFIX_BYTES).contains(&root.len()))
}

// The low length bit says whether the first source root is elided. Both forms
// preserve the literal UTF-8 spelling, including repeated separators and dots.
struct PackedPath<'a> {
    bytes: &'a str,
    tagged_len: u64,
}

impl<'a> PackedPath<'a> {
    fn new(path: &'a str, prefix: Option<&str>) -> Self {
        let suffix = prefix.and_then(|root| path.strip_prefix(root));
        let bytes = suffix.unwrap_or(path);
        Self {
            bytes,
            tagged_len: (bytes.len() as u64) << 1 | u64::from(suffix.is_some()),
        }
    }

    fn len(&self) -> usize {
        var_len(self.tagged_len) + self.bytes.len()
    }

    fn write(&self, output: &mut Vec<u8>) {
        put_var(output, self.tagged_len);
        output.extend_from_slice(self.bytes.as_bytes());
    }
}

fn read_path<'a>(
    input: &mut &'a [u8],
    prefix: Option<&str>,
    expanded: &mut u64,
) -> Option<Cow<'a, str>> {
    let tagged_len = read_var(input)?;
    let bytes = read_utf8(input, tagged_len >> 1)?;
    let prefix = if tagged_len & 1 != 0 {
        Some(prefix?)
    } else {
        None
    };
    account_expanded_path(
        expanded,
        bytes.len() + prefix.map(str::len).unwrap_or_default(),
    )?;
    if let Some(prefix) = prefix {
        let mut path = String::with_capacity(prefix.len() + bytes.len());
        path.push_str(prefix);
        path.push_str(bytes);
        Some(Cow::Owned(path))
    } else {
        Some(Cow::Borrowed(bytes))
    }
}

fn account_expanded_path(total: &mut u64, len: usize) -> Option<()> {
    *total = total.checked_add(len as u64)?;
    (*total <= MAX_CACHE_FILE_BYTES).then_some(())
}

const COMPLETE: u8 = 1 << 0;
const HAS_PATH: u8 = 1 << 1;
const HAS_NAME: u8 = 1 << 2;
const HAS_PARENT: u8 = 1 << 3;
const HAS_KIND: u8 = 1 << 4;
const KNOWN_FLAGS: u8 = COMPLETE | HAS_PATH | HAS_NAME | HAS_PARENT | HAS_KIND;

fn derived_fields(path: &str) -> (&str, &str, &'static str) {
    #[cfg(unix)]
    if let Some((parent, name)) = path.rsplit_once('/') {
        // Common directory paths have a normal last component and need no
        // parent normalization. Retain Path's handling of unusual endings.
        if !name.is_empty()
            && name != "."
            && name != ".."
            && !parent.ends_with('/')
            && !parent.ends_with("/.")
        {
            let parent = if parent.is_empty() { "/" } else { parent };
            return (name, parent, kind_from_name(name));
        }
    }
    // Equivalent to file_name/parent/extension in new_entry, sharing the
    // component traversal instead of parsing each long path three times.
    use std::path::Component;
    let mut components = Path::new(path).components();
    match components.next_back() {
        Some(Component::Normal(name)) => {
            let name = name.to_str().unwrap_or(path);
            let parent = components.as_path().to_str().unwrap_or_default();
            (name, parent, kind_from_name(name))
        }
        Some(Component::CurDir | Component::ParentDir) => (
            path,
            components.as_path().to_str().unwrap_or_default(),
            "directory",
        ),
        _ => (path, "", "directory"),
    }
}

fn kind_from_name(name: &str) -> &'static str {
    if name.ends_with(".app") && name.len() > 4 {
        "application"
    } else {
        "directory"
    }
}

struct IndexRow<'a> {
    key: PackedPath<'a>,
    flags: u8,
    row: &'a DiskEntry,
}

impl<'a> IndexRow<'a> {
    fn new(key: &'a str, row: &'a DiskEntry, prefix: Option<&str>) -> Self {
        let mut flags = u8::from(row.complete) * COMPLETE;
        // Only elide fields when derivation exactly matches the original row.
        // Preserve overridden labels, distinct map keys and unusual paths.
        let (name, parent, kind) = derived_fields(&row.path);
        for (different, bit) in [
            (row.path != key, HAS_PATH),
            (row.name != name, HAS_NAME),
            (row.parent_path != parent, HAS_PARENT),
            (row.kind != kind, HAS_KIND),
        ] {
            if different {
                flags |= bit;
            }
        }
        Self {
            key: PackedPath::new(key, prefix),
            flags,
            row,
        }
    }

    fn overrides(&self) -> impl Iterator<Item = &str> {
        [
            (HAS_PATH, self.row.path.as_str()),
            (HAS_NAME, self.row.name.as_str()),
            (HAS_PARENT, self.row.parent_path.as_str()),
            (HAS_KIND, self.row.kind.as_str()),
        ]
        .into_iter()
        .filter_map(|(bit, value)| (self.flags & bit != 0).then_some(value))
    }

    fn counters(&self) -> [u64; 4] {
        [
            self.row.allocated_bytes,
            self.row.logical_bytes,
            self.row.file_count,
            self.row.directory_count,
        ]
    }

    fn len(&self) -> usize {
        self.key.len()
            + 1
            + self.counters().into_iter().map(var_len).sum::<usize>()
            + self.overrides().map(string_len).sum::<usize>()
    }

    fn write(&self, buffer: &mut BoundedBuffer) -> Option<()> {
        if !buffer.room(self.len()) {
            return None;
        }
        self.key.write(&mut buffer.bytes);
        buffer.bytes.push(self.flags);
        for counter in self.counters() {
            put_var(&mut buffer.bytes, counter);
        }
        for value in self.overrides() {
            put_string(&mut buffer.bytes, value);
        }
        Some(())
    }
}

pub(super) fn index_row_len(key: &str, row: &DiskEntry, prefix: Option<&str>) -> usize {
    IndexRow::new(key, row, prefix).len()
}

fn read_count(input: &mut &[u8], minimum_row: usize, row_limit: usize) -> Option<usize> {
    let count = read_u32(input)? as usize;
    (count <= row_limit && count <= input.len() / minimum_row).then_some(count)
}

fn decode_index(mut input: &[u8], prefix: Option<&str>) -> Option<DirectoryIndex> {
    let count = read_count(&mut input, 6, max_index_rows())?;
    let mut index = HashMap::new();
    index.try_reserve(count).ok()?;
    let mut expanded = 0;
    for _ in 0..count {
        let key = read_path(&mut input, prefix, &mut expanded)?;
        let (&flags, rest) = input.split_first()?;
        if flags & !KNOWN_FLAGS != 0 {
            return None;
        }
        input = rest;
        let allocated_bytes = read_var(&mut input)?;
        let logical_bytes = read_var(&mut input)?;
        let file_count = read_var(&mut input)?;
        let directory_count = read_var(&mut input)?;
        let path = if flags & HAS_PATH != 0 {
            read_string(&mut input)?
        } else {
            key.as_ref()
        };
        let (default_name, default_parent, default_kind) = derived_fields(path);
        let name = if flags & HAS_NAME != 0 {
            read_string(&mut input)?
        } else {
            default_name
        };
        let parent_path = if flags & HAS_PARENT != 0 {
            read_string(&mut input)?
        } else {
            default_parent
        };
        let kind = if flags & HAS_KIND != 0 {
            read_string(&mut input)?
        } else {
            default_kind
        };
        let row = DiskEntry {
            path: path.to_owned(),
            name: name.to_owned(),
            parent_path: parent_path.to_owned(),
            kind: kind.to_owned(),
            allocated_bytes,
            logical_bytes,
            file_count,
            directory_count,
            complete: flags & COMPLETE != 0,
        };
        if index.insert(key.into_owned(), row).is_some() {
            return None;
        }
    }
    input.is_empty().then_some(index)
}

fn decode_details(mut input: &[u8], prefix: Option<&str>) -> Option<FileDetails> {
    let count = read_count(&mut input, 3, MAX_DETAIL_ROWS)?;
    let mut details = FileDetails::default();
    details.rows.try_reserve(count).ok()?;
    let mut expanded = 0;
    for _ in 0..count {
        let path = read_path(&mut input, prefix, &mut expanded)?;
        let bytes = read_var(&mut input)?;
        let logical = read_var(&mut input)?;
        details.bytes += FileDetails::cost(Path::new(path.as_ref()));
        if details
            .rows
            .insert(path.into_owned(), (bytes, logical))
            .is_some()
        {
            return None;
        }
    }
    input.is_empty().then_some(details)
}

#[test]
fn navigation_absence_never_excludes_published_paths_or_guesses_when_saturated() {
    let paths: Vec<_> = (0..4096)
        .map(|id| format!("/scope/🗂/directory-{id}"))
        .collect();
    let mut proof = NavigationAbsence(vec![0; NavigationAbsence::size(paths.len())]);
    for path in &paths {
        proof.insert(path);
    }
    let index_seal = 17;
    let serialize = |proof: &NavigationAbsence| {
        let mut bits = vec![0; proof.0.len() * 2 + 16];
        proof.write_hex(&mut bits, index_seal);
        serde_json::value::RawValue::from_string(
            serde_json::to_string(std::str::from_utf8(&bits).unwrap()).unwrap(),
        )
        .unwrap()
    };
    let raw = serialize(&proof);
    assert!(NavigationAbsence::decode(&raw, index_seal + 1).is_none());
    let decoded = NavigationAbsence::decode(&raw, index_seal).unwrap();
    assert!(paths.iter().all(|path| !decoded.proves_absent(path)));
    assert!((0..64).any(|id| decoded.proves_absent(&format!("/unknown/{id}"))));

    proof.0.fill(0xff);
    let saturated = NavigationAbsence::decode(&serialize(&proof), index_seal).unwrap();
    assert!(!saturated.proves_absent("/outside-the-filled-filter"));
}

#[cfg(all(test, unix))]
#[test]
fn derived_fields_match_native_path_components() {
    for prefix in [
        "",
        "/",
        "//",
        "./",
        "/root/",
        "relative/",
        "/root//",
        "/root/./",
        "/root/../",
        "././",
    ] {
        for tail in [
            "",
            "/",
            "file",
            "../file/",
            ".",
            "..",
            ".app",
            "..app",
            "file.app",
            "🗂.app",
            "nested/a/../b",
        ] {
            let path = format!("{prefix}{tail}");
            let row = new_entry(Path::new(&path), true);
            assert_eq!(
                derived_fields(&path),
                (
                    row.name.as_str(),
                    row.parent_path.as_str(),
                    row.kind.as_str()
                ),
                "{path:?}"
            );
        }
    }
}

// A barrier with no changed paths advances the measurement and history IDs.
// Reuse the exact sealed CUBC tables, including file coverage and absence proof.
pub(super) fn reheader(
    path: &Path,
    previous: &str,
    cache: &Cache,
    limit: u64,
) -> Option<(Vec<u8>, Option<fs::File>)> {
    let mut file = open_cache_file(path)?;
    if !is_binary(&mut file)? {
        return None;
    }
    let size = file.metadata().ok()?.len();
    let parts = sections(&mut file, size)?;
    let bytes = parts.header.read(&mut file)?;
    let header = decode_header(&bytes)?;
    if header.key != cache.key
        || header.snapshot.scan_id != previous
        || header.snapshot.roots != cache.snapshot.roots
    {
        return None;
    }
    let proof = header
        .navigation_absence_v1
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
    let mut encoded = serde_json::to_vec(&HeaderRef {
        version: CACHE_VERSION,
        navigation_index_seal: header.navigation_index_seal.as_deref()?,
        navigation_projection_omitted: None,
        navigation_absence_v1: proof.as_deref(),
        key: &cache.key,
        snapshot: &cache.snapshot,
        index_complete: header.index_complete,
    })
    .ok()?;
    let can_clone = encoded.len() <= bytes.len() && size <= limit;
    if can_clone {
        encoded.resize(bytes.len(), b' ');
    }
    let len = 12 + encoded.len() as u64 + size - parts.header.after();
    if len > limit {
        return None;
    }
    let mut data = Vec::with_capacity(len as usize);
    data.extend_from_slice(&MAGIC);
    data.extend_from_slice(&CACHE_VERSION.to_le_bytes());
    data.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
    data.extend_from_slice(&encoded);
    let offset = data.len() + 4;
    file.seek(SeekFrom::Start(parts.header.after())).ok()?;
    (&mut file)
        .take(size - parts.header.after())
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 != len {
        return None;
    }
    header.check_index_seal(&data[offset..offset + parts.index.length as usize])?;
    Some((data, can_clone.then_some(file)))
}

// Whitespace at the end of a JSON header is valid in every CUBC v4 reader.
// Leave enough room for a longer scan method and generation on the next run.
pub(super) fn reserve_header(data: &mut Vec<u8>, limit: u64) {
    const EXTRA: usize = 64;
    if data.len() as u64 + EXTRA as u64 > limit || !data.starts_with(&MAGIC) {
        return;
    }
    let size = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let end = 12 + size;
    let len = data.len();
    data.resize(len + EXTRA, 0);
    data.copy_within(end..len, end + EXTRA);
    data[end..end + EXTRA].fill(b' ');
    data[8..12].copy_from_slice(&((size + EXTRA) as u32).to_le_bytes());
}

#[cfg(target_os = "macos")]
pub(super) fn clone_for_header(source: &fs::File, temp: &Path) -> Option<fs::File> {
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawFd};
    let dst = std::ffi::CString::new(temp.as_os_str().as_bytes()).ok()?;
    // SAFETY: source is the exact validated CUBC descriptor. fclonefileat
    // creates an independent inode exclusively and never updates the source.
    if unsafe { libc::fclonefileat(source.as_raw_fd(), libc::AT_FDCWD, dst.as_ptr(), 0) } != 0 {
        return None;
    }
    let opened = fs::OpenOptions::new()
        .write(true)
        .custom_flags(0x20000000 | libc::O_NONBLOCK)
        .open(temp)
        .ok();
    if opened.is_none() {
        let _ = fs::remove_file(temp);
    }
    opened
}
