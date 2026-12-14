// CoreFoundation handles typed top-level values (including binary plists and
// entitlement arrays) and Unicode normalization without invoking plutil.
use std::ffi::c_void;
use std::ptr::null;
type Ref = *const c_void;
#[repr(C)]
struct Range {
    location: isize,
    length: isize,
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(obj: Ref);
    fn CFGetTypeID(obj: Ref) -> usize;
    fn CFDataCreate(allocator: Ref, bytes: *const u8, length: isize) -> Ref;
    fn CFPropertyListCreateWithData(
        allocator: Ref,
        data: Ref,
        flags: usize,
        format: Ref,
        error: Ref,
    ) -> Ref;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dict: Ref, key: Ref) -> Ref;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(array: Ref) -> isize;
    fn CFArrayGetValueAtIndex(array: Ref, index: isize) -> Ref;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithBytes(
        allocator: Ref,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: u8,
    ) -> Ref;
    fn CFStringGetLength(s: Ref) -> isize;
    fn CFStringGetCharacters(s: Ref, range: Range, out: *mut u16);
    fn CFStringCreateMutableCopy(allocator: Ref, capacity: isize, s: Ref) -> Ref;
    fn CFStringNormalize(s: Ref, form: isize);
    fn CFStringFold(s: Ref, flags: usize, locale: Ref);
}

// Only Create/Copy results are owned. Values returned by Get remain
// borrowed from the immutable dictionary until copied into Rust strings.
struct Owned(Ref);
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}
fn owned(r: Ref) -> Option<Owned> {
    (!r.is_null()).then(|| Owned(r))
}
fn string(s: &str) -> Option<Owned> {
    unsafe {
        owned(CFStringCreateWithBytes(
            null(),
            s.as_ptr(),
            s.len() as isize,
            0x08000100,
            0,
        ))
    }
}
fn text(r: Ref) -> Option<String> {
    unsafe {
        if r.is_null() || CFGetTypeID(r) != CFStringGetTypeID() {
            return None;
        }
        let length = CFStringGetLength(r);
        if !(0..=65536).contains(&length) {
            return None;
        }
        let mut chars = vec![0; length as usize];
        CFStringGetCharacters(
            r,
            Range {
                location: 0,
                length,
            },
            chars.as_mut_ptr(),
        );
        String::from_utf16(&chars).ok()
    }
}
pub(crate) fn fold(s: &str, search: bool) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let folded = || unsafe {
        let original = string(s)?;
        let copy = owned(CFStringCreateMutableCopy(null(), 0, original.0))?;
        CFStringNormalize(copy.0, if search { 1 } else { 0 });
        CFStringFold(copy.0, if search { 1 | 128 } else { 1 }, null());
        text(copy.0)
    };
    folded().unwrap_or_else(|| s.to_lowercase())
}
pub(crate) struct Dictionary(Owned);
impl Dictionary {
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        unsafe {
            let data = owned(CFDataCreate(null(), bytes.as_ptr(), bytes.len() as isize))?;
            let dict = owned(CFPropertyListCreateWithData(
                null(),
                data.0,
                0,
                null(),
                null(),
            ))?;
            (CFGetTypeID(dict.0) == CFDictionaryGetTypeID()).then_some(Self(dict))
        }
    }
    fn value(&self, key: &str) -> Option<Ref> {
        let key = string(key)?;
        let value = unsafe { CFDictionaryGetValue(self.0 .0, key.0) };
        (!value.is_null()).then_some(value)
    }
    pub(crate) fn get(&self, key: &str) -> Option<String> {
        text(self.value(key)?)
    }
    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.value(key).is_some()
    }
    // Preserve array positions so callers can distinguish a non-string
    // first argument from a valid string later in the array.
    pub(crate) fn strings(&self, key: &str) -> impl Iterator<Item = Option<String>> + '_ {
        self.value(key)
            .filter(|&v| unsafe { CFGetTypeID(v) == CFArrayGetTypeID() })
            .into_iter()
            .flat_map(|array| unsafe {
                (0..CFArrayGetCount(array)).map(move |i| text(CFArrayGetValueAtIndex(array, i)))
            })
    }
}
