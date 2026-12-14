//! Plist readers for fast bundle lookup and typed macOS metadata.
#[cfg(target_os = "macos")]
pub(crate) mod cf;
use std::borrow::Cow;

const KEY: &str = "CFBundleIdentifier";
const MAX_DEPTH: usize = 256;
const MAX_OBJECTS: usize = 1_000_000;

#[cfg(test)]
pub(super) const LATIN1_FIXTURE: &[u8] = b"<?xml version='1.0' encoding='ISO-8859-1'?>\n<plist version='1.0'><dict><key>DisplayName</key><string>Caf\xe9</string><key>CFBundleIdentifier</key><string>com.example.latin</string></dict></plist>";

pub(crate) enum PlistLookup {
    Recognized(Option<String>),
    Unsupported,
}

pub(crate) fn bundle_identifier(data: &[u8]) -> PlistLookup {
    if data.starts_with(b"bplist00") {
        return PlistLookup::Recognized(Binary::parse(data).and_then(|p| p.bundle_id()));
    }
    let wide_xml = if let Some(bytes) = data.strip_prefix(b"\xff\xfe") {
        Some((bytes, true))
    } else if let Some(bytes) = data.strip_prefix(b"\xfe\xff") {
        Some((bytes, false))
    } else if data.starts_with(b"<\0?\0") || data.starts_with(b"<\0p\0") {
        Some((data, true))
    } else if data.starts_with(b"\0<\0?") || data.starts_with(b"\0<\0p") {
        Some((data, false))
    } else {
        None
    };
    if let Some((bytes, little)) = wide_xml {
        return match decode_utf16(bytes, little) {
            Some(xml) if xml.trim_start().starts_with('<') => {
                let byte_order = if little { "UTF-16LE" } else { "UTF-16BE" };
                if xml_encoding(&xml).is_some_and(|encoding| {
                    !encoding.eq_ignore_ascii_case("UTF-16")
                        && !encoding.eq_ignore_ascii_case(byte_order)
                }) {
                    PlistLookup::Unsupported
                } else {
                    PlistLookup::Recognized(xml_bundle_id(&xml))
                }
            }
            Some(_) => PlistLookup::Unsupported,
            None => PlistLookup::Recognized(None),
        };
    }
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    if data
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        == Some(b'<')
    {
        let Ok(xml) = std::str::from_utf8(data) else {
            // The bundle ID itself may be ASCII even if another field was
            // written as Latin-1 or another encoding we don't decode.
            return PlistLookup::Unsupported;
        };
        if xml_encoding(xml).is_some_and(|encoding| !encoding.eq_ignore_ascii_case("UTF-8")) {
            return PlistLookup::Unsupported;
        }
        return PlistLookup::Recognized(xml_bundle_id(xml));
    }
    PlistLookup::Unsupported
}

fn decode_utf16(data: &[u8], little: bool) -> Option<String> {
    let words = data.chunks_exact(2);
    if !words.remainder().is_empty() {
        return None;
    }
    char::decode_utf16(words.map(|word| {
        if little {
            u16::from_le_bytes([word[0], word[1]])
        } else {
            u16::from_be_bytes([word[0], word[1]])
        }
    }))
    .collect::<Result<_, _>>()
    .ok()
}

fn xml_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn xml_encoding(xml: &str) -> Option<&str> {
    let rest = xml.trim_start_matches(xml_space).strip_prefix("<?xml")?;
    if !rest.starts_with(xml_space) {
        return None;
    }
    let (mut attributes, _) = rest.split_once("?>")?;
    while !attributes.trim_start_matches(xml_space).is_empty() {
        let (name, value, remaining) = xml_attribute(attributes)?;
        if name == "encoding" {
            return Some(value);
        }
        attributes = remaining;
    }
    None
}

fn xml_text(text: &str, entities: bool) -> Option<Cow<'_, str>> {
    let valid = |c| matches!(c, '\t' | '\r' | '\n' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}');
    if !text.chars().all(valid) {
        return None;
    }
    let text = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };
    if !entities || !text.contains('&') {
        return Some(text);
    }
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text.as_ref();
    while let Some((prefix, entity)) = rest.split_once('&') {
        decoded.push_str(prefix);
        let (entity, suffix) = entity.split_once(';')?;
        let value = match entity {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "apos" => '\'',
            "quot" => '"',
            name => {
                let (digits, radix) = if let Some(hex) = name.strip_prefix("#x") {
                    (hex, 16)
                } else {
                    (name.strip_prefix('#')?, 10)
                };
                if digits.is_empty()
                    || !digits
                        .bytes()
                        .all(|b| b.is_ascii_digit() || radix == 16 && b.is_ascii_hexdigit())
                {
                    return None;
                }
                char::from_u32(u32::from_str_radix(digits, radix).ok()?).filter(|&c| valid(c))?
            }
        };
        decoded.push(value);
        rest = suffix;
    }
    decoded.push_str(rest);
    Some(Cow::Owned(decoded))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tag {
    Plist,
    Dict,
    Array,
    Key,
    String,
    Integer,
    Real,
    Data,
    Date,
    True,
    False,
}
impl Tag {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "plist" => Self::Plist,
            "dict" => Self::Dict,
            "array" => Self::Array,
            "key" => Self::Key,
            "string" => Self::String,
            "integer" => Self::Integer,
            "real" => Self::Real,
            "data" => Self::Data,
            "date" => Self::Date,
            "true" => Self::True,
            "false" => Self::False,
            _ => return None,
        })
    }
}

struct Element<'a> {
    tag: Tag,
    // A plist expects one dictionary. A dictionary expects alternating keys and values.
    awaiting_child: bool,
    text: Option<Cow<'a, str>>,
}

fn finish_element<'a>(
    element: Element<'a>,
    tag: Tag,
    stack_empty: bool,
    wanted: &mut bool,
    id: &mut Option<Cow<'a, str>>,
) -> Option<()> {
    if element.tag != tag
        || match tag {
            Tag::Plist => element.awaiting_child || !stack_empty,
            Tag::Dict => !element.awaiting_child,
            _ => false,
        }
    {
        return None;
    }
    if let Some(text) = element.text {
        match tag {
            Tag::Key => *wanted = text == KEY,
            Tag::String => *id = Some(text),
            _ => return None,
        }
    }
    Some(())
}

fn end_markup(text: &str, doctype: bool) -> Option<usize> {
    let mut quote = None;
    let mut brackets = 0u32;
    for (i, byte) in text.bytes().enumerate() {
        if let Some(q) = quote {
            if q == byte {
                quote = None;
            }
            continue;
        }
        match byte {
            b'\'' | b'"' => quote = Some(byte),
            b'[' if doctype => brackets = brackets.checked_add(1)?,
            b']' if doctype => brackets = brackets.checked_sub(1)?,
            b'>' if brackets == 0 => return Some(i),
            b'<' if !doctype => return None,
            _ => {}
        }
    }
    None
}

fn xml_attribute(attributes: &str) -> Option<(&str, &str, &str)> {
    let (name, rest) = attributes.trim_start_matches(xml_space).split_once('=')?;
    let name = name.trim_end_matches(xml_space);
    let mut chars = name.chars();
    let start = |c: char| c.is_alphabetic() || c == '_' || c == ':';
    if !start(chars.next()?) || !chars.all(|c| start(c) || c.is_numeric() || matches!(c, '-' | '.'))
    {
        return None;
    }
    let rest = rest.trim_start_matches(xml_space);
    let quote = rest.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let (value, remaining) = rest[1..].split_once(quote)?;
    if value.contains('<') || remaining.chars().next().is_some_and(|c| !xml_space(c)) {
        return None;
    }
    Some((name, value, remaining))
}

fn start_tag(markup: &str) -> Option<Tag> {
    let (name, mut attrs) = markup.split_once(xml_space).unwrap_or((markup, ""));
    let tag = Tag::parse(name)?;
    while !attrs.is_empty() {
        let (_, value, remaining) = xml_attribute(attrs)?;
        xml_text(value, true)?;
        attrs = remaining;
    }
    Some(tag)
}

fn append_xml<'a>(stack: &mut [Element<'a>], raw: &'a str, entities: bool) -> Option<()> {
    if let Some(element) = stack.last_mut() {
        match element.tag {
            Tag::Plist | Tag::Dict | Tag::Array | Tag::True | Tag::False => {}
            _ => {
                let text = xml_text(raw, entities)?;
                if let Some(value) = &mut element.text {
                    if value.is_empty() {
                        *value = text;
                    } else {
                        value.to_mut().push_str(&text);
                    }
                }
                return Some(());
            }
        }
    }
    raw.chars().all(xml_space).then_some(())
}

fn xml_bundle_id(mut xml: &str) -> Option<String> {
    xml = xml.trim_start_matches('\u{feff}');
    let mut stack = Vec::<Element<'_>>::new();
    let mut have_document = false;
    let mut have_doctype = false;
    let mut wanted = false;
    let mut result = None;
    while !xml.is_empty() {
        if !xml.starts_with('<') {
            let end = xml.find('<').unwrap_or(xml.len());
            append_xml(&mut stack, &xml[..end], true)?;
            xml = &xml[end..];
            continue;
        }
        if let Some(comment) = xml.strip_prefix("<!--") {
            xml = comment.split_once("-->")?.1;
            continue;
        }
        if let Some(pi) = xml.strip_prefix("<?") {
            xml = pi.split_once("?>")?.1;
            continue;
        }
        if let Some(cdata) = xml.strip_prefix("<![CDATA[") {
            let (raw, tail) = cdata.split_once("]]>")?;
            if stack.is_empty() {
                return None;
            }
            append_xml(&mut stack, raw, false)?;
            xml = tail;
            continue;
        }
        if let Some(doctype) = xml.strip_prefix("<!DOCTYPE") {
            if have_document || have_doctype {
                return None;
            }
            have_doctype = true;
            xml = &doctype[end_markup(doctype, true)? + 1..];
            continue;
        }
        if let Some(end_tag) = xml.strip_prefix("</") {
            let (name, tail) = end_tag.split_once('>')?;
            let tag = Tag::parse(name.trim_end_matches(xml_space))?;
            finish_element(
                stack.pop()?,
                tag,
                stack.is_empty(),
                &mut wanted,
                &mut result,
            )?;
            xml = tail;
            continue;
        }
        let raw = &xml[1..];
        let end = end_markup(raw, false)?;
        let raw_tag = raw[..end].trim_end_matches(xml_space);
        let (name, empty) = raw_tag.strip_suffix('/').map_or((raw_tag, false), |tag| {
            (tag.trim_end_matches(xml_space), true)
        });
        let tag = start_tag(name)?;
        let depth = stack.len();
        if depth >= MAX_DEPTH {
            return None;
        }
        let mut capture = false;
        match stack.last_mut() {
            None if tag == Tag::Plist && !have_document => have_document = true,
            Some(parent)
                if parent.tag == Tag::Plist && parent.awaiting_child && tag == Tag::Dict =>
            {
                parent.awaiting_child = false
            }
            Some(parent) if parent.tag == Tag::Dict && parent.awaiting_child && tag == Tag::Key => {
                parent.awaiting_child = false;
                capture = depth == 2;
            }
            Some(parent)
                if parent.tag == Tag::Dict
                    && !parent.awaiting_child
                    && tag != Tag::Key
                    && tag != Tag::Plist =>
            {
                parent.awaiting_child = true;
                if depth == 2 && std::mem::take(&mut wanted) {
                    result = None;
                    capture = tag == Tag::String;
                }
            }
            Some(parent) if parent.tag == Tag::Array && tag != Tag::Key && tag != Tag::Plist => {}
            _ => return None,
        }
        let element = Element {
            tag,
            awaiting_child: matches!(tag, Tag::Plist | Tag::Dict),
            text: capture.then_some(Cow::Borrowed("")),
        };
        if empty {
            finish_element(element, tag, stack.is_empty(), &mut wanted, &mut result)?;
        } else {
            stack.push(element);
        }
        xml = &raw[end + 1..];
    }
    if !stack.is_empty() {
        return None;
    }
    result.map(Cow::into_owned)
}

struct Binary<'a> {
    data: &'a [u8],
    offsets: &'a [u8],
    offset_width: usize,
    reference_width: usize,
    count: usize,
    root: usize,
}

enum Object<'a> {
    Ascii(&'a [u8]),
    Wide(&'a [u8]),
    Utf8(&'a [u8]),
    References { refs: &'a [u8], dict: Option<usize> },
    Scalar,
}

fn be_usize(bytes: &[u8]) -> Option<usize> {
    bytes.iter().try_fold(0usize, |value, &byte| {
        value.checked_mul(256)?.checked_add(byte as usize)
    })
}

impl<'a> Binary<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let trailer_start = data.len().checked_sub(32)?;
        let trailer = data.get(trailer_start..)?;
        let offset_width = trailer[6] as usize;
        let reference_width = trailer[7] as usize;
        let count = be_usize(&trailer[8..16])?;
        let root = be_usize(&trailer[16..24])?;
        let table = be_usize(&trailer[24..])?;
        if !(1..=8).contains(&offset_width)
            || !(1..=8).contains(&reference_width)
            || count > MAX_OBJECTS
            || root >= count
            || table < 8
            || table.checked_add(count.checked_mul(offset_width)?)? != trailer_start
            || (count - 1)
                .checked_shr((reference_width * 8) as u32)
                .is_some_and(|value| value != 0)
        {
            return None;
        }
        Some(Self {
            data: &data[..table],
            offsets: &data[table..trailer_start],
            offset_width,
            reference_width,
            count,
            root,
        })
    }

    fn object(&self, index: usize) -> Option<Object<'a>> {
        if index >= self.count {
            return None;
        }
        let offset_position = index.checked_mul(self.offset_width)?;
        let offset = be_usize(
            self.offsets
                .get(offset_position..offset_position.checked_add(self.offset_width)?)?,
        )?;
        if offset < 8 {
            return None;
        }
        let (&marker, bytes) = self.data.get(offset..)?.split_first()?;
        let kind = marker >> 4;
        let low = (marker & 15) as usize;
        let counted = || {
            if low != 15 {
                return Some((low, bytes));
            }
            let (&len_marker, bytes) = bytes.split_first()?;
            if !(0x10..=0x13).contains(&len_marker) {
                return None;
            }
            let width = 1 << (len_marker & 15);
            Some((be_usize(bytes.get(..width)?)?, bytes.get(width..)?))
        };
        Some(match kind {
            0 if matches!(low, 0 | 8 | 9) => Object::Scalar,
            1 if low <= 4 => {
                bytes.get(..1 << low)?;
                Object::Scalar
            }
            2 if matches!(low, 2 | 3) => {
                bytes.get(..1 << low)?;
                Object::Scalar
            }
            3 if low == 3 => {
                bytes.get(..8)?;
                Object::Scalar
            }
            4..=7 => {
                let (count, bytes) = counted()?;
                let payload = bytes.get(..count.checked_mul(if kind == 6 { 2 } else { 1 })?)?;
                match kind {
                    4 => Object::Scalar,
                    5 => Object::Ascii(payload),
                    6 => Object::Wide(payload),
                    7 => Object::Utf8(payload),
                    _ => return None,
                }
            }
            8 => {
                bytes.get(..low + 1)?;
                Object::Scalar
            }
            0xa..=0xd => {
                let (count, bytes) = counted()?;
                if count > MAX_OBJECTS {
                    return None;
                }
                let dict = (kind == 0xd).then_some(count);
                let length = count
                    .checked_mul(self.reference_width)?
                    .checked_mul(if dict.is_some() { 2 } else { 1 })?;
                Object::References {
                    refs: bytes.get(..length)?,
                    dict,
                }
            }
            _ => return None,
        })
    }

    fn validate(
        &self,
        index: usize,
        state: &mut [u8],
        depth: usize,
        budget: &mut usize,
    ) -> Option<()> {
        if depth >= MAX_DEPTH {
            return None;
        }
        match *state.get(index)? {
            1 => return None,     // ancestor back edge
            2 => return Some(()), // valid shared object
            _ => {}
        }
        state[index] = 1;
        if let Object::References { refs, .. } = self.object(index)? {
            *budget = budget.checked_sub(refs.len())?;
            for reference in refs.chunks_exact(self.reference_width) {
                self.validate(be_usize(reference)?, state, depth + 1, budget)?;
            }
        }
        state[index] = 2;
        Some(())
    }

    fn bundle_id(&self) -> Option<String> {
        let Object::References {
            refs,
            dict: Some(count),
        } = self.object(self.root)?
        else {
            return None;
        };
        let mut budget = self.data.len();
        self.validate(self.root, &mut vec![0; self.count], 0, &mut budget)?;
        let (keys, values) = refs.split_at(count.checked_mul(self.reference_width)?);
        let mut selected = None;
        for (key, value) in keys
            .chunks_exact(self.reference_width)
            .zip(values.chunks_exact(self.reference_width))
        {
            let matches = match self.object(be_usize(key)?)? {
                Object::Ascii(bytes) | Object::Utf8(bytes) => bytes == KEY.as_bytes(),
                Object::Wide(bytes) => bytes
                    .chunks_exact(2)
                    .map(|w| u16::from_be_bytes([w[0], w[1]]))
                    .eq(KEY.encode_utf16()),
                _ => return None,
            };
            if matches {
                selected = Some(be_usize(value)?);
            }
        }
        match self.object(selected?)? {
            Object::Ascii(bytes) if bytes.is_ascii() => {
                std::str::from_utf8(bytes).ok().map(str::to_owned)
            }
            Object::Utf8(bytes) => std::str::from_utf8(bytes).ok().map(str::to_owned),
            Object::Wide(bytes) => decode_utf16(bytes, false),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recognized(data: &[u8]) -> Option<String> {
        match bundle_identifier(data) {
            PlistLookup::Recognized(result) => result,
            PlistLookup::Unsupported => panic!("did not recognize plist encoding"),
        }
    }

    fn bplist(objects: &[&[u8]]) -> Vec<u8> {
        let mut data = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for object in objects {
            offsets.push(u8::try_from(data.len()).unwrap());
            data.extend_from_slice(object);
        }
        let table = data.len() as u64;
        data.extend_from_slice(&offsets);
        data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]);
        data.extend_from_slice(&(objects.len() as u64).to_be_bytes());
        data.extend_from_slice(&0u64.to_be_bytes());
        data.extend_from_slice(&table.to_be_bytes());
        data
    }

    #[test]
    fn xml_only_reads_the_top_level_key_and_decodes_entities() {
        let xml = r#"<?xml version="1.0"?><!DOCTYPE plist SYSTEM "unread>">
            <plist version='1.0'><dict>
            <key>Nested</key><array><dict><key>CFBundleIdentifier</key><string>wrong</string></dict></array>
            <key>CFBundle&#x49;dentifier</key><!--comment--><string>com.a&amp;b<!--keep--><![CDATA[>]]>&#46;应用</string>
            </dict></plist>"#;
        assert_eq!(recognized(xml.as_bytes()).as_deref(), Some("com.a&b>.应用"));
        let mut wide = vec![0xfe, 0xff];
        wide.extend(xml.encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(recognized(&wide).as_deref(), Some("com.a&b>.应用"));
        for invalid in [
            "<plist><dict><key>nested</key><dict><key>CFBundleIdentifier</key><string>bad</string></dict></dict></plist>",
            "<plist><dict><key>CFBundleIdentifier</key><integer>1</integer></dict></plist>",
            "<plist><dict><key>CFBundleIdentifier</key><string>&unknown;</string></dict></plist>",
            "<plist><dict><key>CFBundleIdentifier</key><string>oops</dict></plist>",
            "<plist><dict><key>CFBundleIdentifier</key><string unterminated>oops</string></dict></plist>",
        ] {
            assert_eq!(recognized(invalid.as_bytes()), None, "{invalid}");
        }
        assert!(matches!(
            bundle_identifier(b"{ CFBundleIdentifier = com.old; }"),
            PlistLookup::Unsupported
        ));
    }

    #[test]
    fn xml_falls_back_on_unsupported_declared_or_non_utf8_content() {
        assert!(matches!(
            bundle_identifier(LATIN1_FIXTURE),
            PlistLookup::Unsupported
        ));
        let ascii_latin1: Vec<_> = LATIN1_FIXTURE
            .iter()
            .map(|&byte| if byte == 0xe9 { b'e' } else { byte })
            .collect();
        assert!(matches!(
            bundle_identifier(&ascii_latin1),
            PlistLookup::Unsupported
        ));
        let spaced = std::str::from_utf8(&ascii_latin1)
            .unwrap()
            .replace("encoding=", "encoding = ");
        assert!(matches!(
            bundle_identifier(spaced.as_bytes()),
            PlistLookup::Unsupported
        ));
        let undeclared = LATIN1_FIXTURE.splitn(2, |&b| b == b'\n').nth(1).unwrap();
        assert!(matches!(
            bundle_identifier(undeclared),
            PlistLookup::Unsupported
        ));
        let utf8 = std::str::from_utf8(&ascii_latin1)
            .unwrap()
            .replace("ISO-8859-1", "utf-8");
        assert_eq!(
            recognized(utf8.as_bytes()).as_deref(),
            Some("com.example.latin")
        );
        let utf16 = utf8.replace("utf-8", "UTF-16");
        let mut encoded = vec![0xff, 0xfe];
        encoded.extend(utf16.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(recognized(&encoded).as_deref(), Some("com.example.latin"));
    }

    #[test]
    fn binary_supports_ascii_and_utf16_and_rejects_bad_graphs() {
        let key = b"\x5f\x10\x12CFBundleIdentifier";
        let ascii = bplist(&[&[0xd1, 1, 2], key, b"\x55com.a"]);
        assert_eq!(recognized(&ascii).as_deref(), Some("com.a"));
        let unicode = bplist(&[
            &[0xd1, 1, 2],
            key,
            &[0x63, 0x5e, 0x94, 0xd8, 0x3d, 0xde, 0x80],
        ]);
        assert_eq!(recognized(&unicode).as_deref(), Some("应🚀"));
        for end in 8..ascii.len() {
            assert_eq!(recognized(&ascii[..end]), None, "prefix {end}");
        }
        let cycle = bplist(&[&[0xd2, 1, 3, 2, 4], key, b"\x55com.a", b"\x51x", &[0xa1, 4]]);
        assert_eq!(recognized(&cycle), None);
        let missing = bplist(&[&[0xd1, 1, 20], key, b"\x55com.a"]);
        assert_eq!(recognized(&missing), None);
        let huge = bplist(&[b"\xdf\x13\xff\xff\xff\xff\xff\xff\xff\xff"]);
        assert_eq!(recognized(&huge), None);
        let nested = bplist(&[&[0xd1, 1, 2], b"\x51x", &[0xd1, 3, 4], key, b"\x55com.a"]);
        assert_eq!(recognized(&nested), None);
    }
}
