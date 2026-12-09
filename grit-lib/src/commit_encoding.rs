//! Git commit encoding labels (`encoding` header, `i18n.commitEncoding`) mapped to codecs.
//!
//! Git's `ISO-8859-1` is strict Latin-1; `encoding_rs` maps that label to Windows-1252, so we
//! handle Latin-1 separately.

use encoding_rs::Encoding;

pub(crate) fn is_iso_8859_1(label: &str) -> bool {
    matches!(
        label.trim().to_ascii_lowercase().as_str(),
        "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1"
    )
}

/// Map each byte to U+0000..U+00FF for Git-style line diffs on non-UTF-8 blobs.
pub(crate) fn decode_latin1(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len());
    for &b in bytes {
        s.push(char::from_u32(u32::from(b)).unwrap_or('\u{FFFD}'));
    }
    s
}

/// Encode Unicode to Latin-1 bytes when every scalar is in U+0000..=U+00FF.
///
/// Used for `working-tree-encoding` smudge; returns `None` if any character is unrepresentable
/// (Git reports a conversion failure instead of substituting bytes).
pub(crate) fn encode_latin1_strict(unicode: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(unicode.len());
    for c in unicode.chars() {
        let cp = u32::from(c);
        if cp > 0xFF {
            return None;
        }
        out.push(cp as u8);
    }
    Some(out)
}

/// Encode a string produced by [`decode_latin1`] back to raw bytes for patch output.
pub(crate) fn encode_latin1_lossy(unicode: &str) -> Vec<u8> {
    unicode
        .chars()
        .map(|c| {
            let cp = u32::from(c);
            if cp <= 0xFF {
                cp as u8
            } else {
                b'?'
            }
        })
        .collect()
}

/// Latin-1 working-tree bytes → UTF-8 blob bytes (Git `working-tree-encoding` clean filter).
pub(crate) fn worktree_latin1_to_utf8_bytes(bytes: &[u8]) -> Vec<u8> {
    decode_latin1(bytes).into_bytes()
}

/// UTF-8 blob bytes → Latin-1 working-tree bytes (Git smudge filter).
pub(crate) fn utf8_bytes_to_worktree_latin1(utf8: &[u8]) -> Option<Vec<u8>> {
    let s = std::str::from_utf8(utf8).ok()?;
    encode_latin1_strict(s)
}

/// Find the offset of the first byte that is not part of a strictly valid UTF-8
/// sequence, with the same rules as Git's `find_invalid_utf8` (commit.c).
///
/// This is stricter than [`core::str::from_utf8`]: in addition to rejecting
/// malformed/overlong sequences and surrogates, it also rejects the Unicode
/// non-characters `U+xxFFFE`, `U+xxFFFF`, and the range `U+FDD0..=U+FDEF`, which
/// Rust's standard library accepts. Returns `None` when the whole buffer is valid.
///
/// Diffs call this on every blob side, so it leans on the standard library's
/// validator and only decodes the few characters that could be non-characters.
#[must_use]
pub fn find_invalid_utf8(buf: &[u8]) -> Option<usize> {
    let (valid, malformed_at) = match std::str::from_utf8(buf) {
        Ok(text) => (text, None),
        Err(err) => {
            let end = err.valid_up_to();
            let prefix = buf.get(..end).unwrap_or_default();
            (std::str::from_utf8(prefix).unwrap_or_default(), Some(end))
        }
    };
    first_noncharacter(valid).or(malformed_at)
}

/// Byte offset of the first Unicode non-character in `text`.
///
/// Every non-character (`U+FDD0..=U+FDEF` and `U+xxFFFE`/`U+xxFFFF` in any plane) is
/// encoded with a lead byte of `0xEF` or above, so only characters starting with such a
/// byte are decoded.
pub(crate) fn first_noncharacter(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    while let Some(at) = find_byte_at_least(bytes, pos, 0xEF) {
        let ch = text.get(at..)?.chars().next()?;
        let cp = u32::from(ch);
        if cp & 0xFFFE == 0xFFFE || (0xFDD0..=0xFDEF).contains(&cp) {
            return Some(at);
        }
        pos = at + ch.len_utf8();
    }
    None
}

/// Offset of the first byte `>= min` in `bytes[from..]`.
///
/// Scans fixed-size blocks with a branch-free maximum so the compiler can vectorize the
/// common case of a block with no such byte.
fn find_byte_at_least(bytes: &[u8], from: usize, min: u8) -> Option<usize> {
    const BLOCK: usize = 64;
    let mut base = from;
    for block in bytes.get(from..)?.chunks(BLOCK) {
        if block.iter().fold(0u8, |acc, &b| acc.max(b)) >= min {
            return block.iter().position(|&b| b >= min).map(|p| base + p);
        }
        base += block.len();
    }
    None
}

/// Whether `buf` is strictly valid UTF-8 per Git's rules (see [`find_invalid_utf8`]).
#[must_use]
pub fn is_strict_utf8(buf: &[u8]) -> bool {
    find_invalid_utf8(buf).is_none()
}

/// Git stores the commit message body with a trailing newline when non-empty.
#[must_use]
pub fn ensure_body_trailing_newline(mut bytes: Vec<u8>) -> Vec<u8> {
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    bytes
}

/// Resolve an encoding label the way Git uses it in config and commit objects.
///
/// Git accepts names like `eucJP` that [`Encoding::for_label`] does not recognize.
/// ISO-8859-1 is handled separately as strict Latin-1 and returns `None`.
#[must_use]
pub fn resolve(label: &str) -> Option<&'static Encoding> {
    let t = label.trim();
    if t.is_empty() || is_iso_8859_1(t) {
        return None;
    }
    let normalized = t.replace('_', "-");
    let lower = normalized.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "eucjp" => "euc-jp",
        "cp932" | "mskanji" | "sjis" => "shift_jis",
        _ => normalized.as_str(),
    };
    Encoding::for_label(mapped.as_bytes()).or_else(|| Encoding::for_label(t.as_bytes()))
}

/// Encode `unicode` for storage in a commit message body using Git's encoding name.
#[must_use]
pub fn encode_unicode(label: &str, unicode: &str) -> Option<Vec<u8>> {
    let t = label.trim();
    let raw = if is_iso_8859_1(t) {
        encode_latin1_lossy(unicode)
    } else {
        let enc = resolve(t)?;
        let (cow, _, _) = enc.encode(unicode);
        cow.into_owned()
    };
    Some(ensure_body_trailing_newline(raw))
}

/// Encode a single header field (author/committer line) without adding a trailing newline.
#[must_use]
pub fn encode_header_text(label: &str, unicode: &str) -> Option<Vec<u8>> {
    let t = label.trim();
    if is_iso_8859_1(t) {
        return Some(encode_latin1_lossy(unicode));
    }
    let enc = resolve(t)?;
    let (cow, _, _) = enc.encode(unicode);
    Some(cow.into_owned())
}

/// Decode `bytes` using Git's encoding name, or lossy UTF-8 if unknown.
#[must_use]
pub fn decode_bytes(label: Option<&str>, bytes: &[u8]) -> String {
    if let Some(l) = label {
        if is_iso_8859_1(l) {
            return decode_latin1(bytes);
        }
        if let Some(enc) = resolve(l) {
            let (cow, _) = enc.decode_without_bom_handling(bytes);
            return cow.into_owned();
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Prepare a commit message for storage per `i18n.commitEncoding` (or equivalent).
///
/// When the configured encoding is not UTF-8, returns [`Some`] raw bytes for the body
/// and sets `encoding` in the commit object; otherwise UTF-8 is stored without an
/// `encoding` header.
#[must_use]
pub fn finalize_stored_commit_message(
    message: String,
    commit_encoding: Option<&str>,
) -> (String, Option<String>, Option<Vec<u8>>) {
    let is_utf8 = match commit_encoding {
        None => true,
        Some(e) => e.eq_ignore_ascii_case("utf-8") || e.eq_ignore_ascii_case("utf8"),
    };
    if is_utf8 {
        return (message, None, None);
    }
    let Some(label) = commit_encoding.filter(|s| !s.trim().is_empty()) else {
        return (message, None, None);
    };
    let Some(raw) = encode_unicode(label, &message) else {
        return (message, None, None);
    };
    (message, Some(label.to_owned()), Some(raw))
}

/// Raw `author` / `committer` header payloads for a new commit object.
///
/// When `encoding` is unset or UTF-8, returns empty vectors so
/// [`crate::objects::serialize_commit`] writes the Unicode [`String`] fields as UTF-8.
/// When `encoding` is non-UTF-8, encodes the full identity lines (name, email, timestamp)
/// for storage in that charset.
#[must_use]
pub fn identity_raw_for_serialized_commit(
    encoding: &Option<String>,
    author: &str,
    committer: &str,
) -> (Vec<u8>, Vec<u8>) {
    let is_utf8 = match encoding.as_deref() {
        None => true,
        Some(e) => e.eq_ignore_ascii_case("utf-8") || e.eq_ignore_ascii_case("utf8"),
    };
    if is_utf8 {
        return (Vec::new(), Vec::new());
    }
    let Some(label) = encoding.as_deref() else {
        return (Vec::new(), Vec::new());
    };
    let author_raw = encode_header_text(label, author).unwrap_or_default();
    let committer_raw = encode_header_text(label, committer).unwrap_or_default();
    (author_raw, committer_raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_utf8_accepts_plain_ascii_and_multibyte() {
        assert!(is_strict_utf8(b"Commit message\n"));
        // Valid multi-byte UTF-8 (Latin small letter a with acute, CJK).
        assert!(is_strict_utf8("Ábçdèfg はれひほふ".as_bytes()));
        // ISO-2022-JP is a 7-bit encoding using ESC control bytes; valid UTF-8.
        assert!(is_strict_utf8(b"\x1b$B$O$l$R$[$U\x1b(B"));
    }

    #[test]
    fn strict_utf8_rejects_surrogates() {
        // Encoded surrogate U+D800 (ED A0 80) — invalid in UTF-8.
        assert_eq!(find_invalid_utf8(b"abc\xed\xa0\x80"), Some(3));
        assert!(!is_strict_utf8(b"\xed\xa0\x80"));
    }

    #[test]
    fn strict_utf8_rejects_overlong_sequences() {
        // Overlong encoding of U+0029 and the C0 A0 "fake space".
        assert!(!is_strict_utf8(b"\xe0\x82\xa9"));
        assert!(!is_strict_utf8(b"\xc0\xa0"));
    }

    #[test]
    fn strict_utf8_rejects_noncharacters_rust_would_accept() {
        // U+10FFFE non-character: F4 8F BF BE.
        assert!(core::str::from_utf8(b"\xf4\x8f\xbf\xbe").is_ok());
        assert!(!is_strict_utf8(b"\xf4\x8f\xbf\xbe"));
        // U+FDD0 (in the U+FDD0..=U+FDEF non-character block): EF B7 90.
        assert!(core::str::from_utf8(b"\xef\xb7\x90").is_ok());
        assert!(!is_strict_utf8(b"\xef\xb7\x90"));
    }

    /// Straightforward per-character decoder written from the UTF-8 definition plus
    /// Git's non-character rule; the fast path must agree with it on every input.
    fn reference_find_invalid_utf8(buf: &[u8]) -> Option<usize> {
        let mut i = 0usize;
        while i < buf.len() {
            let lead = buf[i];
            let (len, min, mut cp) = match lead {
                0x00..=0x7F => {
                    i += 1;
                    continue;
                }
                0xC0..=0xDF => (2, 0x80, u32::from(lead & 0x1F)),
                0xE0..=0xEF => (3, 0x800, u32::from(lead & 0x0F)),
                0xF0..=0xF7 => (4, 0x1_0000, u32::from(lead & 0x07)),
                _ => return Some(i),
            };
            let Some(tail) = buf.get(i + 1..i + len) else {
                return Some(i);
            };
            for &b in tail {
                if b & 0xC0 != 0x80 {
                    return Some(i);
                }
                cp = (cp << 6) | u32::from(b & 0x3F);
            }
            let noncharacter = cp & 0xFFFE == 0xFFFE || (0xFDD0..=0xFDEF).contains(&cp);
            if cp < min || cp > 0x10_FFFF || (0xD800..=0xDFFF).contains(&cp) || noncharacter {
                return Some(i);
            }
            i += len;
        }
        None
    }

    fn assert_matches_reference(buf: &[u8]) {
        assert_eq!(
            find_invalid_utf8(buf),
            reference_find_invalid_utf8(buf),
            "input {buf:02x?}"
        );
    }

    #[test]
    fn strict_utf8_matches_reference_for_every_short_sequence() {
        for a in 0..=255u8 {
            assert_matches_reference(&[a]);
            for b in 0..=255u8 {
                assert_matches_reference(&[a, b]);
                if a >= 0xE0 {
                    for c in 0..=255u8 {
                        assert_matches_reference(&[a, b, c]);
                    }
                }
            }
        }
    }

    #[test]
    fn strict_utf8_matches_reference_for_four_byte_sequences() {
        let tails = [
            0x00, 0x7F, 0x80, 0x8F, 0x90, 0xAF, 0xB7, 0xBE, 0xBF, 0xC0, 0xFF,
        ];
        for lead in 0xF0..=0xFFu8 {
            for second in 0..=255u8 {
                for &third in &tails {
                    for &fourth in &tails {
                        assert_matches_reference(&[lead, second, third, fourth]);
                    }
                }
            }
        }
    }

    #[test]
    fn strict_utf8_reports_offsets_inside_long_buffers() {
        let filler = "fn main() { println!(\"héllo\"); }\n".repeat(20);
        let bad: [&[u8]; 6] = [
            b"\xef\xbf\xbe",
            b"\xef\xb7\xaf",
            b"\xf0\x9f\xbf\xbf",
            b"\xed\xa0\x80",
            b"\xff",
            b"\xe2\x82",
        ];
        for insert in bad {
            for split in [0, 1, 63, 64, 65, filler.len()] {
                let mut buf = filler.as_bytes()[..split].to_vec();
                buf.extend_from_slice(insert);
                buf.extend_from_slice(&filler.as_bytes()[split..]);
                assert_eq!(find_invalid_utf8(&buf), Some(split), "insert {insert:02x?}");
                assert_matches_reference(&buf);
            }
        }
        // Valid characters with high lead bytes on either side of a block boundary.
        let mut buf = "a".repeat(62).into_bytes();
        buf.extend_from_slice("\u{FFFD}\u{1F600}\u{FDCF}\u{FDF0}".as_bytes());
        assert_eq!(find_invalid_utf8(&buf), None);
        assert_matches_reference(&buf);
        // A non-character before a malformed byte is reported first.
        assert_eq!(find_invalid_utf8(b"ab\xef\xbf\xbfcd\xff"), Some(2));
    }

    #[test]
    fn latin1_round_trips_through_encode_and_decode() {
        let unicode = "Áéí óú";
        let encoded = encode_header_text("ISO8859-1", unicode).expect("latin1 encodes");
        assert_eq!(encoded, vec![0xC1, 0xE9, 0xED, 0x20, 0xF3, 0xFA]);
        assert_eq!(decode_bytes(Some("ISO8859-1"), &encoded), unicode);
    }

    #[test]
    fn iso8859_1_aliases_for_worktree_encoding() {
        for label in ["latin1", "ISO8859-1", "ISO-8859-1", "latin-1", "  LATIN1  "] {
            assert!(is_iso_8859_1(label), "expected Latin-1 alias: {label}");
        }
    }

    #[test]
    fn worktree_latin1_round_trip_bytes() {
        let worktree = b"h\xe9llo\n";
        let utf8_blob = worktree_latin1_to_utf8_bytes(worktree);
        assert_eq!(utf8_blob, b"h\xc3\xa9llo\n");
        assert_eq!(
            utf8_bytes_to_worktree_latin1(&utf8_blob).as_deref(),
            Some(worktree.as_slice())
        );
    }

    #[test]
    fn worktree_latin1_smudge_rejects_unrepresentable_utf8() {
        let euro_utf8 = b"\xe2\x82\xac\n";
        assert!(utf8_bytes_to_worktree_latin1(euro_utf8).is_none());
        assert_eq!(
            encode_latin1_lossy(std::str::from_utf8(euro_utf8).unwrap()),
            b"?\n",
            "commit-message path stays lossy"
        );
    }
}
