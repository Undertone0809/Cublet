//! The same SHA-256 over the uncompressed v1 body on every platform.
#[cfg(not(target_os = "macos"))]
use sha2::Digest;

#[cfg(not(target_os = "macos"))]
pub(in crate::macdisk::compact_tree) struct Sha256Hasher(sha2::Sha256);

#[cfg(not(target_os = "macos"))]
impl Sha256Hasher {
    pub fn new() -> Self {
        Self(sha2::Sha256::new())
    }
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    pub fn finalize(self) -> [u8; 32] {
        self.0.finalize().into()
    }
}

// CC_SHA256_CTX in CommonCrypto/CommonDigest.h. CC_LONG is uint32_t even on
// LP64. CommonCrypto is part of libSystem, already linked by Rust on macOS.
#[cfg(target_os = "macos")]
#[repr(C)]
pub(in crate::macdisk::compact_tree) struct Sha256Hasher {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn CC_SHA256_Init(ctx: *mut Sha256Hasher) -> i32;
    fn CC_SHA256_Update(ctx: *mut Sha256Hasher, data: *const std::ffi::c_void, len: u32) -> i32;
    fn CC_SHA256_Final(out: *mut u8, ctx: *mut Sha256Hasher) -> i32;
}

#[cfg(target_os = "macos")]
impl Sha256Hasher {
    pub fn new() -> Self {
        let mut ctx = Self {
            count: [0; 2],
            hash: [0; 8],
            wbuf: [0; 16],
        };
        // SAFETY: the uniquely borrowed C-layout context lives through the call.
        assert_eq!(unsafe { CC_SHA256_Init(&mut ctx) }, 1);
        ctx
    }
    pub fn update(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(u32::MAX as usize) {
            // SAFETY: the slice is readable for precisely this CC_LONG length.
            assert_eq!(
                unsafe { CC_SHA256_Update(self, chunk.as_ptr().cast(), chunk.len() as u32) },
                1
            );
        }
    }
    pub fn finalize(mut self) -> [u8; 32] {
        let mut digest = [0; 32];
        // SAFETY: output is CC_SHA256_DIGEST_LENGTH bytes, independent of ctx.
        assert_eq!(
            unsafe { CC_SHA256_Final(digest.as_mut_ptr(), &mut self) },
            1
        );
        digest
    }
}

impl Sha256Hasher {
    pub fn digest(bytes: &[u8]) -> [u8; 32] {
        let mut hash = Self::new();
        hash.update(bytes);
        hash.finalize()
    }
}

#[cfg(test)]
mod tests {
    use super::Sha256Hasher;
    use sha2::{Digest, Sha256};

    #[test]
    fn platform_hash_matches_sha2_empty_small_and_multiple_blocks() {
        let big: Vec<_> = (0..2 * super::super::BODY_CHUNK + 17)
            .map(|n| n as u8)
            .collect();
        for bytes in [&[][..], &b"abc"[..], big.as_slice()] {
            let expected: [u8; 32] = Sha256::digest(bytes).into();
            assert_eq!(Sha256Hasher::digest(bytes), expected);
            let mut streaming = Sha256Hasher::new();
            for chunk in bytes.chunks(1079) {
                streaming.update(chunk);
            }
            assert_eq!(streaming.finalize(), expected);
        }
    }
}
