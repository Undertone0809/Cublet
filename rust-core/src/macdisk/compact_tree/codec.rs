//! CUBT v1 compact directory-tree persistence.
//!
//! The file has two fixed 512-byte header slots followed by one bounded body.
//! On macOS the body is encoded as independent LZ4 blocks; elsewhere it is
//! stored verbatim. The SHA-256 in each header covers the uncompressed body,
//! and the header checksum binds that digest to its metadata. A load always
//! hashes the complete decoded body before returning it. Republish can then
//! update the inactive fixed-size header slot without rewriting the tree.
use super::*;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

const MAGIC: [u8; 4] = *b"CUBT";
const VERSION: u32 = 1;
const HEADER_SLOT: usize = 512;
const HEADER_SLOTS: u64 = (HEADER_SLOT * 2) as u64;
const HEADER_CHECKSUM_OFFSET: usize = HEADER_SLOT - 32;
const HEADER_PREFIX_BYTES: usize = HEADER_CHECKSUM_OFFSET;
const BODY_CHUNK: usize = 1024 * 1024;
const ROW_BYTES: usize = 72;
const ALIVE_BIT: u16 = 0x8000;
const NAME_LENGTH_MASK: u16 = !ALIVE_BIT;
const MAX_SCAN_ID_BYTES: usize = 256;
const MAX_META_BYTES: usize = 256 * 1024 * 1024;
// This is independent of the current cache admission budget: five million
// rows alone need 360 MB uncompressed, while their cache may compress smaller.
const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const ROOT_PARENT: u32 = u32::MAX;
const RAW_BLOCK_BIT: u32 = 0x8000_0000;
const BLOCK_LENGTH_MASK: u32 = !RAW_BLOCK_BIT;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static VERIFIED_FILES: OnceLock<Mutex<HashMap<PathBuf, VerifiedFile>>> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
struct MutableMeta {
    scan_id: String,
    captured_at_ms: u64,
    fsevent_id: u64,
}

impl MutableMeta {
    fn from_meta(meta: &TreeMeta) -> Self {
        Self {
            scan_id: meta.scan_id.clone(),
            captured_at_ms: meta.captured_at_ms,
            fsevent_id: meta.fsevent_id,
        }
    }

    fn apply(&self, meta: &mut TreeMeta) {
        meta.scan_id = self.scan_id.clone();
        meta.captured_at_ms = self.captured_at_ms;
        meta.fsevent_id = self.fsevent_id;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileGeneration {
    length: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileGeneration {
    fn from_metadata(metadata: &fs::Metadata) -> Option<Self> {
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            length: metadata.len(),
            modified: metadata.modified().ok()?,
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Clone)]
struct VerifiedFile {
    generation: FileGeneration,
    body_digest: [u8; 32],
    selected_sequence: u64,
    current_meta: MutableMeta,
}

#[derive(Clone)]
struct Header {
    algorithm: u8,
    sequence: u64,
    body_len: u64,
    payload_len: u64,
    meta_len: u32,
    directory_count: u32,
    device_count: u32,
    names_len: u64,
    body_digest: [u8; 32],
    mutable: MutableMeta,
}

impl Header {
    fn encode(&self) -> io::Result<[u8; HEADER_SLOT]> {
        let scan_id = self.mutable.scan_id.as_bytes();
        if scan_id.is_empty()
            || scan_id.len() > MAX_SCAN_ID_BYTES
            || self.mutable.scan_id.as_bytes().contains(&0)
        {
            return Err(invalid_input("scan_id is empty, too long, or contains NUL"));
        }
        if self.sequence == 0 {
            return Err(invalid_input("CUBT header sequence must be nonzero"));
        }
        let mut bytes = [0u8; HEADER_SLOT];
        bytes[0..4].copy_from_slice(&MAGIC);
        bytes[4..8].copy_from_slice(&VERSION.to_le_bytes());
        bytes[8] = self.algorithm;
        bytes[12..20].copy_from_slice(&self.sequence.to_le_bytes());
        bytes[20..28].copy_from_slice(&self.body_len.to_le_bytes());
        bytes[28..36].copy_from_slice(&self.payload_len.to_le_bytes());
        bytes[36..40].copy_from_slice(&self.meta_len.to_le_bytes());
        bytes[40..44].copy_from_slice(&self.directory_count.to_le_bytes());
        bytes[44..48].copy_from_slice(&self.device_count.to_le_bytes());
        bytes[48..56].copy_from_slice(&self.names_len.to_le_bytes());
        bytes[56..58].copy_from_slice(&(scan_id.len() as u16).to_le_bytes());
        bytes[58..58 + scan_id.len()].copy_from_slice(scan_id);
        bytes[314..322].copy_from_slice(&self.mutable.captured_at_ms.to_le_bytes());
        bytes[322..330].copy_from_slice(&self.mutable.fsevent_id.to_le_bytes());
        bytes[330..362].copy_from_slice(&self.body_digest);
        let checksum: [u8; 32] = Sha256::digest(&bytes[..HEADER_PREFIX_BYTES]).into();
        bytes[HEADER_CHECKSUM_OFFSET..].copy_from_slice(&checksum);
        Ok(bytes)
    }

    fn decode(bytes: &[u8; HEADER_SLOT]) -> Option<Self> {
        if bytes[0..4] != MAGIC
            || read_u32(bytes, 4)? != VERSION
            || bytes[9..12].iter().any(|byte| *byte != 0)
            || bytes[362..HEADER_CHECKSUM_OFFSET]
                .iter()
                .any(|byte| *byte != 0)
        {
            return None;
        }
        let checksum: [u8; 32] = Sha256::digest(&bytes[..HEADER_PREFIX_BYTES]).into();
        if bytes[HEADER_CHECKSUM_OFFSET..] != checksum {
            return None;
        }
        let algorithm = bytes[8];
        if algorithm > 1 {
            return None;
        }
        let sequence = read_u64(bytes, 12)?;
        let body_len = read_u64(bytes, 20)?;
        let payload_len = read_u64(bytes, 28)?;
        let meta_len = read_u32(bytes, 36)?;
        let directory_count = read_u32(bytes, 40)?;
        let device_count = read_u32(bytes, 44)?;
        let names_len = read_u64(bytes, 48)?;
        let scan_len = read_u16(bytes, 56)? as usize;
        if sequence == 0 || scan_len == 0 || scan_len > MAX_SCAN_ID_BYTES {
            return None;
        }
        if bytes[58 + scan_len..314].iter().any(|byte| *byte != 0) {
            return None;
        }
        let scan_id = std::str::from_utf8(&bytes[58..58 + scan_len])
            .ok()?
            .to_owned();
        if scan_id.as_bytes().contains(&0) {
            return None;
        }
        let mut body_digest = [0u8; 32];
        body_digest.copy_from_slice(&bytes[330..362]);
        let header = Self {
            algorithm,
            sequence,
            body_len,
            payload_len,
            meta_len,
            directory_count,
            device_count,
            names_len,
            body_digest,
            mutable: MutableMeta {
                scan_id,
                captured_at_ms: read_u64(bytes, 314)?,
                fsevent_id: read_u64(bytes, 322)?,
            },
        };
        header.validate_lengths().then_some(header)
    }

    fn validate_lengths(&self) -> bool {
        if self.algorithm > 1 || self.body_len > MAX_BODY_BYTES || self.payload_len > MAX_FILE_BYTES
        {
            return false;
        }
        if self.meta_len == 0 || self.meta_len as usize > MAX_META_BYTES {
            return false;
        }
        let Some(rows) = (self.directory_count as u64).checked_mul(ROW_BYTES as u64) else {
            return false;
        };
        let Some(devices) = (self.device_count as u64).checked_mul(8) else {
            return false;
        };
        let expected = (self.meta_len as u64)
            .checked_add(rows)
            .and_then(|length| length.checked_add(devices))
            .and_then(|length| length.checked_add(self.names_len));
        if expected != Some(self.body_len) || self.directory_count == 0 {
            return false;
        }
        if self.device_count > u16::MAX as u32 + 1 || self.names_len > u32::MAX as u64 {
            return false;
        }
        #[cfg(not(target_os = "macos"))]
        if self.algorithm != 0 {
            return false;
        }
        true
    }
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

#[cfg(target_os = "macos")]
mod lz4 {
    use std::ffi::c_void;

    const COMPRESSION_LZ4: i32 = 0x100;

    extern "C" {
        fn compression_encode_scratch_buffer_size(algorithm: i32) -> usize;
        fn compression_decode_scratch_buffer_size(algorithm: i32) -> usize;
        fn compression_encode_buffer(
            dst_buffer: *mut u8,
            dst_size: usize,
            src_buffer: *const u8,
            src_size: usize,
            scratch_buffer: *mut c_void,
            algorithm: i32,
        ) -> usize;
        fn compression_decode_buffer(
            dst_buffer: *mut u8,
            dst_size: usize,
            src_buffer: *const u8,
            src_size: usize,
            scratch_buffer: *mut c_void,
            algorithm: i32,
        ) -> usize;
    }

    pub fn encode_scratch_size() -> usize {
        unsafe { compression_encode_scratch_buffer_size(COMPRESSION_LZ4) }
    }

    pub fn decode_scratch_size() -> usize {
        unsafe { compression_decode_scratch_buffer_size(COMPRESSION_LZ4) }
    }

    pub fn encode(dst: &mut [u8], src: &[u8], scratch: &mut [u8]) -> usize {
        unsafe {
            compression_encode_buffer(
                dst.as_mut_ptr(),
                dst.len(),
                src.as_ptr(),
                src.len(),
                scratch.as_mut_ptr().cast(),
                COMPRESSION_LZ4,
            )
        }
    }

    pub fn decode(dst: &mut [u8], src: &[u8], scratch: &mut [u8]) -> usize {
        unsafe {
            compression_decode_buffer(
                dst.as_mut_ptr(),
                dst.len(),
                src.as_ptr(),
                src.len(),
                scratch.as_mut_ptr().cast(),
                COMPRESSION_LZ4,
            )
        }
    }
}

fn valid_root_path(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes[0] != b'/' || bytes.contains(&0) {
        return false;
    }
    !bytes
        .split(|byte| *byte == b'/')
        .any(|component| component == b"..")
}

fn valid_alias_path(path: &Path, roots: &[PathBuf]) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if !valid_root_path(path.as_os_str().as_bytes()) {
            return false;
        }
    }
    #[cfg(not(unix))]
    if !path.is_absolute() || path.to_string_lossy().contains('\0') {
        return false;
    }
    path.components()
        .all(|component| !matches!(component, std::path::Component::ParentDir))
        && roots
            .iter()
            .any(|root| path != root && path.starts_with(root))
}

fn valid_directory_name(bytes: &[u8], root: bool) -> bool {
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() > NAME_LENGTH_MASK as usize {
        return false;
    }
    if root {
        return valid_root_path(bytes);
    }
    !bytes.contains(&b'/') && bytes != b"." && bytes != b".."
}

fn tree_shape(tree: &CompactTree) -> io::Result<(Vec<u8>, u64)> {
    validate_loaded_tree(tree)?;
    let meta = serde_json::to_vec(&tree.meta)
        .map_err(|error| invalid_input(&format!("CUBT metadata cannot be serialized: {error}")))?;
    if meta.is_empty() || meta.len() > MAX_META_BYTES || meta.len() > u32::MAX as usize {
        return Err(invalid_input("CUBT metadata exceeds the decoder bound"));
    }
    let rows_len = (tree.dirs.len() as u64)
        .checked_mul(ROW_BYTES as u64)
        .ok_or_else(|| invalid_input("CUBT rows length overflows"))?;
    let body_len = (meta.len() as u64)
        .checked_add(rows_len)
        .and_then(|length| length.checked_add((tree.devices.len() as u64) * 8))
        .and_then(|length| length.checked_add(tree.name_arena.len() as u64))
        .ok_or_else(|| invalid_input("CUBT body length overflows"))?;
    if body_len > MAX_BODY_BYTES {
        return Err(invalid_input("CUBT body exceeds the decoder bound"));
    }
    Ok((meta, body_len))
}

fn encode_row(row: &CompactDir, out: &mut [u8; ROW_BYTES]) {
    let mut offset = 0;
    macro_rules! put {
        ($value:expr) => {{
            let bytes = $value.to_le_bytes();
            out[offset..offset + bytes.len()].copy_from_slice(&bytes);
            offset += bytes.len();
        }};
    }
    put!(row.parent);
    put!(row.name_off);
    put!((row.name_len & NAME_LENGTH_MASK) | if row.alive { ALIVE_BIT } else { 0 });
    put!(row.dev_idx);
    put!(row.ino);
    put!(row.direct_alloc);
    put!(row.direct_logical);
    put!(row.own_alloc);
    put!(row.direct_files);
    put!(row.rollup_alloc);
    put!(row.rollup_logical);
    put!(row.rollup_files);
    put!(row.rollup_dirs);
    debug_assert_eq!(offset, ROW_BYTES);
}

fn decode_row(bytes: &[u8; ROW_BYTES]) -> Option<CompactDir> {
    let mut offset = 0;
    macro_rules! get {
        ($ty:ty) => {{
            let length = std::mem::size_of::<$ty>();
            let value = <$ty>::from_le_bytes(bytes.get(offset..offset + length)?.try_into().ok()?);
            offset += length;
            value
        }};
    }
    let parent = get!(u32);
    let name_off = get!(u32);
    let packed_len = get!(u16);
    let dev_idx = get!(u16);
    let row = CompactDir {
        parent,
        name_off,
        name_len: packed_len & NAME_LENGTH_MASK,
        dev_idx,
        ino: get!(u64),
        direct_alloc: get!(u64),
        direct_logical: get!(u64),
        own_alloc: get!(u64),
        direct_files: get!(u32),
        rollup_alloc: get!(u64),
        rollup_logical: get!(u64),
        rollup_files: get!(u32),
        rollup_dirs: get!(u32),
        alive: packed_len & ALIVE_BIT != 0,
    };
    (offset == ROW_BYTES).then_some(row)
}

struct BodyWriter<'a> {
    file: &'a mut File,
    buffer: Vec<u8>,
    digest: Sha256,
    payload_len: u64,
    byte_limit: u64,
    base_len: u64,
    #[cfg(target_os = "macos")]
    scratch: Vec<u8>,
    #[cfg(target_os = "macos")]
    compressed: Vec<u8>,
}

impl<'a> BodyWriter<'a> {
    fn new(file: &'a mut File, byte_limit: u64) -> io::Result<Self> {
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(BODY_CHUNK).map_err(|_| {
            io::Error::new(io::ErrorKind::OutOfMemory, "CUBT chunk allocation failed")
        })?;
        #[cfg(target_os = "macos")]
        let (scratch, compressed) = {
            let scratch_len = lz4::encode_scratch_size();
            let mut scratch = Vec::new();
            scratch.try_reserve_exact(scratch_len).map_err(|_| {
                io::Error::new(io::ErrorKind::OutOfMemory, "LZ4 scratch allocation failed")
            })?;
            scratch.resize(scratch_len, 0);
            let capacity = BODY_CHUNK + BODY_CHUNK / 255 + 32;
            let mut compressed = Vec::new();
            compressed.try_reserve_exact(capacity).map_err(|_| {
                io::Error::new(io::ErrorKind::OutOfMemory, "LZ4 output allocation failed")
            })?;
            compressed.resize(capacity, 0);
            (scratch, compressed)
        };
        Ok(Self {
            file,
            buffer,
            digest: Sha256::new(),
            payload_len: 0,
            byte_limit,
            base_len: HEADER_SLOTS,
            #[cfg(target_os = "macos")]
            scratch,
            #[cfg(target_os = "macos")]
            compressed,
        })
    }

    fn write_bytes(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let available = BODY_CHUNK - self.buffer.len();
            let take = available.min(bytes.len());
            self.buffer.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.buffer.len() == BODY_CHUNK {
                self.flush_chunk()?;
            }
        }
        Ok(())
    }

    fn flush_chunk(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let mut chunk = std::mem::take(&mut self.buffer);
        self.digest.update(&chunk);
        #[cfg(target_os = "macos")]
        {
            let compressed_len = lz4::encode(&mut self.compressed, &chunk, &mut self.scratch);
            if compressed_len > 0 && compressed_len < chunk.len() {
                let stored_len = u32::try_from(compressed_len)
                    .map_err(|_| invalid_data("LZ4 block length exceeds u32"))?;
                let compressed = std::mem::take(&mut self.compressed);
                self.write_frame(chunk.len(), stored_len, &compressed[..compressed_len])?;
                self.compressed = compressed;
            } else {
                self.write_frame(chunk.len(), RAW_BLOCK_BIT | chunk.len() as u32, &chunk)?;
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.write_payload(&chunk)?;
        }
        chunk.clear();
        self.buffer = chunk;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn write_frame(&mut self, raw_len: usize, stored_len: u32, bytes: &[u8]) -> io::Result<()> {
        let mut frame = [0u8; 8];
        frame[..4].copy_from_slice(&(raw_len as u32).to_le_bytes());
        frame[4..].copy_from_slice(&stored_len.to_le_bytes());
        self.write_payload(&frame)?;
        self.write_payload(bytes)
    }

    fn write_payload(&mut self, bytes: &[u8]) -> io::Result<()> {
        let next = self
            .base_len
            .checked_add(self.payload_len)
            .and_then(|length| length.checked_add(bytes.len() as u64))
            .ok_or_else(|| invalid_input("CUBT output length overflows"))?;
        if next > self.byte_limit || next > MAX_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "CUBT cache exceeds its byte limit",
            ));
        }
        self.file.write_all(bytes)?;
        self.payload_len += bytes.len() as u64;
        Ok(())
    }

    fn finish(mut self) -> io::Result<([u8; 32], u64)> {
        self.flush_chunk()?;
        let digest: [u8; 32] = self.digest.finalize().into();
        Ok((digest, self.payload_len))
    }
}

fn write_body(
    tree: &CompactTree,
    meta_bytes: &[u8],
    writer: &mut BodyWriter<'_>,
) -> io::Result<()> {
    writer.write_bytes(meta_bytes)?;
    let mut row_bytes = [0u8; ROW_BYTES];
    for row in &tree.dirs {
        encode_row(row, &mut row_bytes);
        writer.write_bytes(&row_bytes)?;
    }
    let mut devices = Vec::new();
    devices
        .try_reserve_exact(tree.devices.len() * 8)
        .map_err(|_| {
            io::Error::new(io::ErrorKind::OutOfMemory, "CUBT devices allocation failed")
        })?;
    for device in &tree.devices {
        devices.extend_from_slice(&device.to_le_bytes());
    }
    writer.write_bytes(&devices)?;
    for names in tree.name_arena.chunks(BODY_CHUNK) {
        writer.write_bytes(names)?;
    }
    Ok(())
}

fn create_temp(path: &Path) -> io::Result<(PathBuf, File)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| invalid_input("CUBT destination has no file name"))?;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    for _ in 0..32 {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut temp_name = OsString::from(".");
        temp_name.push(file_name);
        temp_name.push(format!(".cubt-{}-{sequence}.tmp", std::process::id()));
        let temp_path = parent.join(temp_name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&temp_path) {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not reserve a unique CUBT temporary file",
    ))
}

fn checked_open(path: &Path, write: bool) -> Option<(File, FileGeneration)> {
    let linked = fs::symlink_metadata(path).ok()?;
    if !linked.file_type().is_file() {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let opened = file.metadata().ok()?;
    #[cfg(unix)]
    if write && std::os::unix::fs::MetadataExt::nlink(&opened) != 1 {
        return None;
    }
    let generation = FileGeneration::from_metadata(&opened)?;
    let linked_generation = FileGeneration::from_metadata(&linked)?;
    (generation == linked_generation).then_some((file, generation))
}

fn still_same_file(path: &Path, file: &File, expected: FileGeneration) -> bool {
    let Some(opened) = file
        .metadata()
        .ok()
        .and_then(|meta| FileGeneration::from_metadata(&meta))
    else {
        return false;
    };
    let Some(linked) = fs::symlink_metadata(path)
        .ok()
        .and_then(|meta| FileGeneration::from_metadata(&meta))
    else {
        return false;
    };
    opened == expected && linked == expected
}

fn read_slot(file: &mut File, slot: usize) -> Option<Header> {
    let offset = (slot * HEADER_SLOT) as u64;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = [0u8; HEADER_SLOT];
    file.read_exact(&mut bytes).ok()?;
    Header::decode(&bytes)
}

fn read_headers(file: &mut File) -> Option<(Header, usize)> {
    let first = read_slot(file, 0);
    let second = read_slot(file, 1);
    match (first, second) {
        (Some(a), Some(b)) if a.sequence > b.sequence => Some((a, 0)),
        (Some(_), Some(b)) => Some((b, 1)),
        (Some(a), None) => Some((a, 0)),
        (None, Some(b)) => Some((b, 1)),
        (None, None) => None,
    }
}

fn file_layout(header: &Header, file_len: u64) -> Option<()> {
    if file_len > MAX_FILE_BYTES || HEADER_SLOTS.checked_add(header.payload_len)? != file_len {
        return None;
    }
    Some(())
}

struct BodyReader {
    header: Header,
    metadata: Vec<u8>,
    rows: Vec<CompactDir>,
    devices: Vec<u64>,
    names: Vec<u8>,
    row_partial: [u8; ROW_BYTES],
    row_partial_len: usize,
    device_partial: [u8; 8],
    device_partial_len: usize,
    body_offset: u64,
    digest: Sha256,
}

impl BodyReader {
    fn new(header: Header) -> io::Result<Self> {
        let mut metadata = Vec::new();
        metadata
            .try_reserve_exact(header.meta_len as usize)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "CUBT metadata allocation failed",
                )
            })?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(header.directory_count as usize)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::OutOfMemory, "CUBT row allocation failed")
            })?;
        let mut devices = Vec::new();
        devices
            .try_reserve_exact(header.device_count as usize)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::OutOfMemory, "CUBT device allocation failed")
            })?;
        let mut names = Vec::new();
        names
            .try_reserve_exact(header.names_len as usize)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::OutOfMemory, "CUBT name allocation failed")
            })?;
        Ok(Self {
            header,
            metadata,
            rows,
            devices,
            names,
            row_partial: [0; ROW_BYTES],
            row_partial_len: 0,
            device_partial: [0; 8],
            device_partial_len: 0,
            body_offset: 0,
            digest: Sha256::new(),
        })
    }

    fn consume(&mut self, bytes: &[u8]) -> io::Result<()> {
        let next = self
            .body_offset
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid_data("CUBT decoded body length overflows"))?;
        if next > self.header.body_len {
            return Err(invalid_data(
                "CUBT decoded body exceeds its declared length",
            ));
        }
        self.digest.update(bytes);
        let mut cursor = 0;
        let metadata_end = self.header.meta_len as u64;
        if self.body_offset < metadata_end {
            let take = ((metadata_end - self.body_offset) as usize).min(bytes.len());
            self.metadata.extend_from_slice(&bytes[..take]);
            cursor += take;
        }
        let row_start = metadata_end;
        let row_end = row_start + self.header.directory_count as u64 * ROW_BYTES as u64;
        let mut absolute = self.body_offset + cursor as u64;
        if absolute < row_end && cursor < bytes.len() {
            let take = ((row_end - absolute) as usize).min(bytes.len() - cursor);
            self.consume_rows(&bytes[cursor..cursor + take])?;
            cursor += take;
            absolute += take as u64;
        }
        let device_end = row_end + self.header.device_count as u64 * 8;
        if absolute < device_end && cursor < bytes.len() {
            let take = ((device_end - absolute) as usize).min(bytes.len() - cursor);
            self.consume_devices(&bytes[cursor..cursor + take])?;
            cursor += take;
        }
        if cursor < bytes.len() {
            self.names.extend_from_slice(&bytes[cursor..]);
        }
        self.body_offset = next;
        Ok(())
    }

    fn consume_rows(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        if self.row_partial_len > 0 {
            let take = (ROW_BYTES - self.row_partial_len).min(bytes.len());
            self.row_partial[self.row_partial_len..self.row_partial_len + take]
                .copy_from_slice(&bytes[..take]);
            self.row_partial_len += take;
            bytes = &bytes[take..];
            if self.row_partial_len == ROW_BYTES {
                self.rows.push(
                    decode_row(&self.row_partial)
                        .ok_or_else(|| invalid_data("invalid CUBT row"))?,
                );
                self.row_partial_len = 0;
            }
        }
        let whole = bytes.len() / ROW_BYTES;
        for record in bytes[..whole * ROW_BYTES].chunks_exact(ROW_BYTES) {
            let row: &[u8; ROW_BYTES] = record
                .try_into()
                .map_err(|_| invalid_data("invalid CUBT row"))?;
            self.rows
                .push(decode_row(row).ok_or_else(|| invalid_data("invalid CUBT row"))?);
        }
        let tail = &bytes[whole * ROW_BYTES..];
        self.row_partial[..tail.len()].copy_from_slice(tail);
        self.row_partial_len = tail.len();
        Ok(())
    }

    fn consume_devices(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        if self.device_partial_len > 0 {
            let take = (8 - self.device_partial_len).min(bytes.len());
            self.device_partial[self.device_partial_len..self.device_partial_len + take]
                .copy_from_slice(&bytes[..take]);
            self.device_partial_len += take;
            bytes = &bytes[take..];
            if self.device_partial_len == 8 {
                self.devices.push(u64::from_le_bytes(self.device_partial));
                self.device_partial_len = 0;
            }
        }
        let whole = bytes.len() / 8;
        for device in bytes[..whole * 8].chunks_exact(8) {
            self.devices
                .push(u64::from_le_bytes(device.try_into().unwrap()));
        }
        let tail = &bytes[whole * 8..];
        self.device_partial[..tail.len()].copy_from_slice(tail);
        self.device_partial_len = tail.len();
        Ok(())
    }

    fn finish(self) -> io::Result<CompactTree> {
        if self.body_offset != self.header.body_len
            || self.metadata.len() != self.header.meta_len as usize
            || self.rows.len() != self.header.directory_count as usize
            || self.devices.len() != self.header.device_count as usize
            || self.names.len() != self.header.names_len as usize
            || self.row_partial_len != 0
            || self.device_partial_len != 0
        {
            return Err(invalid_data("CUBT body sections are truncated"));
        }
        let digest: [u8; 32] = self.digest.finalize().into();
        if digest != self.header.body_digest {
            return Err(invalid_data("CUBT body SHA-256 mismatch"));
        }
        let mut meta: TreeMeta = serde_json::from_slice(&self.metadata)
            .map_err(|error| invalid_data(&format!("invalid CUBT metadata: {error}")))?;
        self.header.mutable.apply(&mut meta);
        let tree = CompactTree {
            dirs: self.rows,
            name_arena: self.names,
            devices: self.devices,
            meta,
        };
        validate_loaded_tree(&tree)?;
        Ok(tree)
    }
}

fn validate_loaded_tree(tree: &CompactTree) -> io::Result<()> {
    if tree.dirs.is_empty() || tree.dirs.len() > u32::MAX as usize {
        return Err(invalid_data("CUBT directory count is invalid"));
    }
    if tree.devices.is_empty() || tree.devices.len() > u16::MAX as usize + 1 {
        return Err(invalid_data("CUBT device count is invalid"));
    }
    if tree.name_arena.len() > u32::MAX as usize {
        return Err(invalid_data("CUBT name arena is too large"));
    }
    for root in &tree.meta.roots {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            if !valid_root_path(root.as_os_str().as_bytes()) {
                return Err(invalid_data("CUBT metadata has an unsafe root path"));
            }
        }
        #[cfg(not(unix))]
        if !root.is_absolute() || root.to_string_lossy().contains('\0') {
            return Err(invalid_data("CUBT metadata has an unsafe root path"));
        }
    }
    if tree
        .meta
        .hardlink_aliases
        .iter()
        .any(|alias| !valid_alias_path(&alias.path, &tree.meta.roots))
    {
        return Err(invalid_data("CUBT hard-link alias escapes its roots"));
    }
    for (index, row) in tree.dirs.iter().enumerate() {
        let start = row.name_off as usize;
        let end = start
            .checked_add(row.name_len as usize)
            .ok_or_else(|| invalid_data("CUBT name range overflows"))?;
        let name = tree
            .name_arena
            .get(start..end)
            .ok_or_else(|| invalid_data("CUBT name range is out of bounds"))?;
        let root = row.parent == ROOT_PARENT;
        if !valid_directory_name(name, root) {
            return Err(invalid_data("CUBT directory name is unsafe"));
        }
        if (!root && row.parent as usize >= index) || row.dev_idx as usize >= tree.devices.len() {
            return Err(invalid_data("CUBT parent or device index is out of bounds"));
        }
    }
    Ok(())
}

fn decode_body(file: &mut File, header: &Header) -> io::Result<CompactTree> {
    file.seek(SeekFrom::Start(HEADER_SLOTS))?;
    let mut body = BodyReader::new(header.clone())?;
    #[cfg(target_os = "macos")]
    let mut scratch = {
        let length = lz4::decode_scratch_size();
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(length).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "LZ4 decode scratch allocation failed",
            )
        })?;
        scratch.resize(length, 0);
        scratch
    };
    let mut payload_left = header.payload_len;
    let mut input = vec![0u8; BODY_CHUNK + 8];
    #[cfg(target_os = "macos")]
    let mut decoded = vec![0u8; BODY_CHUNK];
    if header.algorithm == 0 {
        while payload_left > 0 {
            let count = (payload_left as usize).min(input.len());
            file.read_exact(&mut input[..count])?;
            body.consume(&input[..count])?;
            payload_left -= count as u64;
        }
    } else {
        #[cfg(target_os = "macos")]
        while payload_left > 0 {
            if payload_left < 8 {
                return Err(invalid_data("truncated CUBT LZ4 block header"));
            }
            file.read_exact(&mut input[..8])?;
            payload_left -= 8;
            let raw_len =
                read_u32(&input, 0).ok_or_else(|| invalid_data("invalid CUBT block"))? as usize;
            let stored_tag =
                read_u32(&input, 4).ok_or_else(|| invalid_data("invalid CUBT block"))?;
            let raw = stored_tag & RAW_BLOCK_BIT != 0;
            let stored_len = (stored_tag & BLOCK_LENGTH_MASK) as usize;
            let remaining = header.body_len.saturating_sub(body.body_offset) as usize;
            let expected = remaining.min(BODY_CHUNK);
            if raw_len != expected
                || stored_len == 0
                || stored_len > raw_len
                || stored_len > payload_left as usize
            {
                return Err(invalid_data("CUBT block lengths are inconsistent"));
            }
            let mut stored = Vec::new();
            stored.try_reserve_exact(stored_len).map_err(|_| {
                io::Error::new(io::ErrorKind::OutOfMemory, "CUBT block allocation failed")
            })?;
            stored.resize(stored_len, 0);
            file.read_exact(&mut stored)?;
            payload_left -= stored_len as u64;
            if raw {
                if stored_len != raw_len {
                    return Err(invalid_data("raw CUBT block length mismatch"));
                }
                body.consume(&stored)?;
            } else {
                if stored_len >= raw_len {
                    return Err(invalid_data("non-beneficial CUBT compressed block"));
                }
                let decoded_len = lz4::decode(&mut decoded[..raw_len], &stored, &mut scratch);
                if decoded_len != raw_len {
                    return Err(invalid_data("CUBT LZ4 block is corrupt"));
                }
                body.consume(&decoded[..decoded_len])?;
            }
        }
        #[cfg(not(target_os = "macos"))]
        return Err(invalid_data("this platform cannot decode CUBT LZ4 blocks"));
    }
    if file.stream_position()? != HEADER_SLOTS + header.payload_len {
        return Err(invalid_data("CUBT payload has trailing data"));
    }
    body.finish()
}

fn remember_verified(path: &Path, proof: VerifiedFile) {
    let registry = VERIFIED_FILES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut files) = registry.lock() {
        if files.len() >= 256 && !files.contains_key(path) {
            files.clear();
        }
        files.insert(path.to_path_buf(), proof);
    }
}

fn verified_for(path: &Path) -> Option<VerifiedFile> {
    VERIFIED_FILES.get()?.lock().ok()?.get(path).cloned()
}

impl CompactTree {
    pub(in crate::macdisk) fn load(path: &Path) -> Option<Self> {
        let (mut file, generation) = checked_open(path, false)?;
        let file_len = generation.length;
        if file_len < HEADER_SLOTS || file_len > MAX_FILE_BYTES {
            return None;
        }
        let (header, _) = read_headers(&mut file)?;
        file_layout(&header, file_len)?;
        let tree = decode_body(&mut file, &header).ok()?;
        if !still_same_file(path, &file, generation) {
            return None;
        }
        remember_verified(
            path,
            VerifiedFile {
                generation,
                body_digest: header.body_digest,
                selected_sequence: header.sequence,
                current_meta: header.mutable,
            },
        );
        Some(tree)
    }

    pub(in crate::macdisk) fn save(&self, path: &Path, byte_limit: u64) -> io::Result<()> {
        let (meta_bytes, body_len) = tree_shape(self)?;
        let limit = byte_limit.min(MAX_FILE_BYTES);
        if limit < HEADER_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "CUBT exceeds byte limit",
            ));
        }
        if let Ok(existing) = fs::symlink_metadata(path) {
            if !existing.file_type().is_file() {
                return Err(invalid_input("CUBT destination is not a regular file"));
            }
        }
        let (temp_path, mut file) = create_temp(path)?;
        let write_result = (|| {
            file.write_all(&[0u8; (HEADER_SLOT * 2)])?;
            let mut writer = BodyWriter::new(&mut file, limit)?;
            write_body(self, &meta_bytes, &mut writer)?;
            let (body_digest, payload_len) = writer.finish()?;
            let header = Header {
                algorithm: if cfg!(target_os = "macos") { 1 } else { 0 },
                sequence: 1,
                body_len,
                payload_len,
                meta_len: meta_bytes.len() as u32,
                directory_count: self.dirs.len() as u32,
                device_count: self.devices.len() as u32,
                names_len: self.name_arena.len() as u64,
                body_digest,
                mutable: MutableMeta::from_meta(&self.meta),
            };
            if !header.validate_lengths() {
                return Err(invalid_input("CUBT header lengths are invalid"));
            }
            let bytes = header.encode()?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok((header, body_digest))
        })();
        let (header, body_digest) = match write_result {
            Ok(result) => result,
            Err(error) => {
                drop(file);
                let _ = fs::remove_file(&temp_path);
                return Err(error);
            }
        };
        drop(file);
        if let Err(error) = fs::rename(&temp_path, path) {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
        if let Some((_file, generation)) = checked_open(path, false) {
            remember_verified(
                path,
                VerifiedFile {
                    generation,
                    body_digest,
                    selected_sequence: header.sequence,
                    current_meta: header.mutable,
                },
            );
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if let Ok(directory) = File::open(parent) {
                let _ = directory.sync_all();
            }
        }
        Ok(())
    }

    // This operation changes only a cursor on an already verified body.
    // Callers must select it exclusively for a proven zero-change delta.
    pub(super) fn advance_cursor(
        meta: &TreeMeta,
        path: &Path,
        previous_scan_id: &str,
    ) -> io::Result<()> {
        let mut proof = verified_for(path)
            .ok_or_else(|| invalid_data("CUBT republish requires a previously verified file"))?;
        let (mut file, generation) = checked_open(path, true)
            .ok_or_else(|| invalid_data("CUBT republish target is not a regular file"))?;
        if generation != proof.generation {
            return Err(invalid_data(
                "CUBT file generation changed after verification",
            ));
        }
        let (current, active_slot) = read_headers(&mut file)
            .ok_or_else(|| invalid_data("CUBT republish target has no valid header"))?;
        file_layout(&current, generation.length)
            .ok_or_else(|| invalid_data("CUBT republish target has invalid lengths"))?;
        if current.sequence != proof.selected_sequence
            || current.body_digest != proof.body_digest
            || current.mutable != proof.current_meta
            || current.mutable.scan_id != previous_scan_id
            || proof.current_meta.scan_id != previous_scan_id
        {
            return Err(invalid_data(
                "CUBT republish source does not match the verified generation",
            ));
        }
        let next_meta = MutableMeta::from_meta(meta);
        let updated = Header {
            mutable: next_meta.clone(),
            sequence: current
                .sequence
                .checked_add(1)
                .ok_or_else(|| invalid_data("CUBT header sequence overflow"))?,
            ..current
        };
        let encoded = updated.encode()?;
        let inactive_slot = 1 - active_slot;
        file.seek(SeekFrom::Start((inactive_slot * HEADER_SLOT) as u64))?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        let after = FileGeneration::from_metadata(&file.metadata()?)
            .ok_or_else(|| invalid_data("CUBT republish result is not a regular file"))?;
        if !still_same_file(path, &file, after) {
            return Err(invalid_data("CUBT republish path changed during update"));
        }
        proof.generation = after;
        proof.selected_sequence = updated.sequence;
        proof.current_meta = next_meta;
        remember_verified(path, proof);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture() -> CompactTree {
        let names = b"/tmp/cubt-rootchild".to_vec();
        CompactTree {
            dirs: vec![
                CompactDir {
                    parent: ROOT_PARENT,
                    name_off: 0,
                    name_len: b"/tmp/cubt-root".len() as u16,
                    dev_idx: 0,
                    ino: 11,
                    direct_alloc: 12,
                    direct_logical: 13,
                    own_alloc: 14,
                    direct_files: 15,
                    rollup_alloc: 16,
                    rollup_logical: 17,
                    rollup_files: 18,
                    rollup_dirs: 19,
                    alive: true,
                },
                CompactDir {
                    parent: 0,
                    name_off: b"/tmp/cubt-root".len() as u32,
                    name_len: b"child".len() as u16,
                    dev_idx: 0,
                    ino: 21,
                    direct_alloc: 22,
                    direct_logical: 23,
                    own_alloc: 24,
                    direct_files: 25,
                    rollup_alloc: 26,
                    rollup_logical: 27,
                    rollup_files: 28,
                    rollup_dirs: 29,
                    alive: false,
                },
            ],
            name_arena: names,
            devices: vec![77],
            meta: TreeMeta {
                roots: vec![PathBuf::from("/tmp/cubt-root")],
                scan_id: "scan-1".to_owned(),
                captured_at_ms: 100,
                fsevent_id: 200,
                ..TreeMeta::default()
            },
        }
    }

    fn temp_path(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("cubt-{label}-{}-{nonce}.bin", std::process::id()))
    }

    #[test]
    fn round_trip_preserves_rows_names_devices_and_metadata() {
        let tree = fixture();
        let path = temp_path("roundtrip");
        tree.save(&path, 1024 * 1024).unwrap();
        let loaded = CompactTree::load(&path).unwrap();
        assert_eq!(loaded.dirs.len(), 2);
        assert_eq!(loaded.dirs[0].ino, 11);
        assert!(loaded.dirs[0].alive);
        assert!(!loaded.dirs[1].alive);
        assert_eq!(loaded.name_arena, tree.name_arena);
        assert_eq!(loaded.devices, vec![77]);
        assert_eq!(loaded.meta.scan_id, "scan-1");
        assert_eq!(loaded.meta.captured_at_ms, 100);
        assert_eq!(loaded.meta.fsevent_id, 200);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn round_trip_crosses_multiple_body_blocks() {
        let root = b"/tmp/cubt-large";
        let component = b"multi-block-component-name-with-enough-bytes-0123456789";
        let count = 30_000usize;
        let mut tree = CompactTree {
            dirs: Vec::with_capacity(count + 1),
            name_arena: root.to_vec(),
            devices: vec![77],
            meta: TreeMeta {
                roots: vec![PathBuf::from("/tmp/cubt-large")],
                scan_id: "multi-block".to_owned(),
                ..TreeMeta::default()
            },
        };
        tree.dirs.push(CompactDir {
            parent: ROOT_PARENT,
            name_off: 0,
            name_len: root.len() as u16,
            dev_idx: 0,
            alive: true,
            ..CompactDir::default()
        });
        for index in 0..count {
            let name_off = tree.name_arena.len() as u32;
            tree.name_arena.extend_from_slice(component);
            tree.dirs.push(CompactDir {
                parent: 0,
                name_off,
                name_len: component.len() as u16,
                dev_idx: 0,
                ino: index as u64,
                alive: index % 2 == 0,
                ..CompactDir::default()
            });
        }
        assert!(tree.name_arena.len() > BODY_CHUNK);
        let path = temp_path("multiblock");
        tree.save(&path, 16 * 1024 * 1024).unwrap();
        let loaded = CompactTree::load(&path).unwrap();
        assert_eq!(loaded.dirs.len(), count + 1);
        assert_eq!(loaded.name_arena, tree.name_arena);
        assert_eq!(loaded.dirs[count].ino, (count - 1) as u64);
        assert_eq!(loaded.dirs[count].alive, (count - 1) % 2 == 0);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rejects_truncation_corruption_and_unsafe_names() {
        let tree = fixture();
        let path = temp_path("corrupt");
        tree.save(&path, 1024 * 1024).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(bytes.len() - 1);
        fs::write(&path, bytes).unwrap();
        assert!(CompactTree::load(&path).is_none());
        let _ = fs::remove_file(path);

        let mut unsafe_tree = fixture();
        let child = b"/tmp/cubt-root".len();
        unsafe_tree.name_arena[child..child + 3].copy_from_slice(b"../");
        assert!(unsafe_tree.save(&temp_path("unsafe"), 1024 * 1024).is_err());

        let mut unsafe_alias = fixture();
        unsafe_alias.meta.hardlink_aliases.push(Alias {
            path: PathBuf::from("/tmp/cubt-root/../outside"),
            dev: 1,
            ino: 2,
            alloc: 3,
            logical: 4,
            links: 2,
            symlink: false,
        });
        assert!(unsafe_alias
            .save(&temp_path("unsafe-alias"), 1024 * 1024)
            .is_err());
    }

    #[test]
    fn republish_changes_only_the_header_and_requires_previous_scan_id() {
        let tree = fixture();
        let path = temp_path("republish");
        tree.save(&path, 1024 * 1024).unwrap();
        let mut loaded = CompactTree::load(&path).unwrap();
        let before = fs::read(&path).unwrap();
        loaded.meta.scan_id = "scan-2".to_owned();
        loaded.meta.captured_at_ms = 300;
        loaded.meta.fsevent_id = 400;
        assert!(CompactTree::advance_cursor(&loaded.meta, &path, "incorrect").is_err());
        CompactTree::advance_cursor(&loaded.meta, &path, "scan-1").unwrap();
        let after = fs::read(&path).unwrap();
        assert_eq!(
            &before[HEADER_SLOTS as usize..],
            &after[HEADER_SLOTS as usize..]
        );
        let reloaded = CompactTree::load(&path).unwrap();
        assert_eq!(reloaded.meta.scan_id, "scan-2");
        assert_eq!(reloaded.meta.captured_at_ms, 300);
        assert_eq!(reloaded.meta.fsevent_id, 400);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn create_new_temp_and_byte_limit_are_enforced() {
        let tree = fixture();
        let path = temp_path("limit");
        assert!(tree.save(&path, HEADER_SLOTS - 1).is_err());
        assert!(!path.exists());
        tree.save(&path, 1024 * 1024).unwrap();
        assert!(tree.save(&path, 1024).is_err());
        assert!(CompactTree::load(&path).is_some());
        let _ = fs::remove_file(path);
    }

    #[test]
    #[ignore = "large allocation and disk exercise; run explicitly in release mode"]
    fn round_trip_more_than_five_million_directories() {
        let root = b"/tmp/cubt-many";
        let count = 5_000_001usize;
        let mut tree = CompactTree {
            dirs: Vec::with_capacity(count + 1),
            name_arena: root.to_vec(),
            devices: vec![77],
            meta: TreeMeta {
                roots: vec![PathBuf::from("/tmp/cubt-many")],
                scan_id: "large-roundtrip".to_owned(),
                ..TreeMeta::default()
            },
        };
        tree.dirs.push(CompactDir {
            parent: ROOT_PARENT,
            name_off: 0,
            name_len: root.len() as u16,
            dev_idx: 0,
            alive: true,
            ..CompactDir::default()
        });
        for index in 0..count {
            let name_off = tree.name_arena.len() as u32;
            let name = index.to_string();
            tree.name_arena.extend_from_slice(name.as_bytes());
            tree.dirs.push(CompactDir {
                parent: 0,
                name_off,
                name_len: name.len() as u16,
                dev_idx: 0,
                ino: index as u64,
                alive: true,
                ..CompactDir::default()
            });
        }
        let path = temp_path("many");
        tree.save(&path, 1024 * 1024 * 1024).unwrap();
        let loaded = CompactTree::load(&path).unwrap();
        assert_eq!(loaded.dirs.len(), count + 1);
        assert_eq!(loaded.dirs[count].ino, (count - 1) as u64);
        assert_eq!(loaded.name_arena, tree.name_arena);
        assert!(loaded.dirs.iter().all(|row| row.alive));
        let _ = fs::remove_file(path);
    }
}
