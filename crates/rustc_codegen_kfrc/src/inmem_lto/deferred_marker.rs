//! A deferred stub is a defined, weak ELF symbol. GNU ar includes it in the
//! leading linker index, even with hidden visibility. Ordinary links inspect
//! every dependency, including libstd and libcore; keep their bodies off the
//! hot path. Other archive formats and unindexed inputs retain the raw scan.

use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

const PREFIX: &[u8] = b"__kfrc_inmem_deferred_";
type Marker = (u64, Option<u64>);

pub(super) fn scan_rlib_deferred_marker(path: &Path) -> Option<Marker> {
    scan(File::open(path).ok()?)
}

fn scan(mut reader: impl Read + Seek) -> Option<Marker> {
    let mut buffer = Vec::new();
    if let Some(names) = read_index(&mut reader, &mut buffer) {
        return find_marker(names, true);
    }
    reader.rewind().ok()?;
    buffer.clear();
    reader.read_to_end(&mut buffer).ok()?;
    find_marker(&buffer, false)
}

fn read_index<'a>(reader: &mut impl Read, buf: &'a mut Vec<u8>) -> Option<&'a [u8]> {
    let mut header = [0; 8 + 60];
    reader.read_exact(&mut header).ok()?;
    if &header[..8] != b"!<arch>\n" || &header[66..] != b"`\n" {
        return None;
    }
    let width: usize = match &header[8..24] {
        b"/               " => 4,
        b"/SYM64/         " => 8,
        _ => return None,
    };
    let len = std::str::from_utf8(&header[56..66])
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    if reader.take(len).read_to_end(buf).ok()? as u64 != len {
        return None;
    }
    // Big-endian count, one member offset per symbol, then NUL-terminated names.
    let mut count = [0; 8];
    count[8 - width..].copy_from_slice(buf.get(..width)?);
    let count = usize::try_from(u64::from_be_bytes(count)).ok()?;
    let names = buf.get(count.checked_add(1)?.checked_mul(width)?..)?;
    if count == 0 || names.len() < count || !names.ends_with(&[0]) {
        return None;
    }
    Some(names)
}

fn find_marker(bytes: &[u8], indexed: bool) -> Option<Marker> {
    memchr::memmem::find_iter(bytes, PREFIX).find_map(|start| {
        if indexed && start != 0 && bytes[start - 1] != 0 {
            return None;
        }
        let tail = &bytes[start + PREFIX.len()..];
        let end = tail
            .iter()
            .position(|&b| !(b.is_ascii_hexdigit() || b == b'_'))
            .unwrap_or(tail.len());
        if indexed && tail.get(end) != Some(&0) {
            return None;
        }
        let text = std::str::from_utf8(&tail[..end]).ok()?;
        let (cid, nonce) = match text.split_once('_') {
            Some((cid, nonce)) => (cid, Some(u64::from_str_radix(nonce, 16).ok()?)),
            None => (text, None),
        };
        Some((u64::from_str_radix(cid, 16).ok()?, nonce))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn indexed(width: usize, names: &[&str]) -> Vec<u8> {
        let name = if width == 4 { "/" } else { "/SYM64/" };
        let mut index = (names.len() as u64).to_be_bytes()[8 - width..].to_vec();
        index.resize((1 + names.len()) * width, 0);
        for name in names {
            index.extend_from_slice(name.as_bytes());
            index.push(0);
        }
        let mut bytes = format!("!<arch>\n{name:<16}{:32}{:<10}`\n", "", index.len()).into_bytes();
        assert_eq!(bytes.len(), 68);
        bytes.extend(index);
        bytes
    }

    #[test]
    fn stops_at_linker_index_and_ignores_marker_text_in_data() {
        for width in [4, 8] {
            let mut bytes = indexed(
                width,
                &[
                    "normal",
                    "x__kfrc_inmem_deferred_aa",
                    "__kfrc_inmem_deferred_55_suffix",
                ],
            );
            let end_of_index = bytes.len();
            bytes.extend_from_slice(b"__kfrc_inmem_deferred_abc_123\0");
            let mut cur = Cursor::new(bytes);
            assert_eq!(scan(&mut cur), None);
            assert_eq!(cur.position(), end_of_index as u64);
        }
    }

    #[test]
    fn both_index_formats_recognize_old_and_current_stubs() {
        for width in [4, 8] {
            let old = indexed(width, &["__kfrc_inmem_deferred_0123456789ABCDEF"]);
            assert_eq!(scan(Cursor::new(old)), Some((0x0123456789abcdef, None)));
            let current = indexed(
                width,
                &[
                    "foo",
                    "__kfrc_inmem_deferred_",
                    "__kfrc_inmem_deferred_ffffffffffffffff_0000000000000001",
                    "bar",
                ],
            );
            assert_eq!(scan(Cursor::new(current)), Some((u64::MAX, Some(1))));
        }
    }

    #[test]
    fn fallback_handles_unindexed_short_and_truncated_inputs() {
        let marker = b"__kfrc_inmem_deferred_12_34\0";
        for mut bytes in [vec![], vec![1; 256], indexed(4, &[]), indexed(8, &["x"])] {
            if bytes.len() > 76 {
                bytes[68..76].fill(0xff);
            }
            bytes.extend_from_slice(marker);
            assert_eq!(scan(Cursor::new(bytes)), Some((0x12, Some(0x34))));
        }
        let index = indexed(8, &["no_marker_here"]);
        for len in 0..=index.len() {
            assert_eq!(scan(Cursor::new(&index[..len])), None);
        }
    }
}
