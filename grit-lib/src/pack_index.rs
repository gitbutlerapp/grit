//! Zero-copy in-memory representation of Git pack index (`.idx`) files.

#![allow(dead_code)]

use crate::error::ObjectError;
use crate::error::{Error, Result};
use crate::hash::verify_trailer;
use crate::objects::{HashAlgo, ObjectId};
use crate::pack_map::PackData;
use std::cmp::Ordering;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

type OffsetLookupCache = Arc<Mutex<Option<Vec<(u64, u32)>>>>;

#[cfg(test)]
mod probe {
    use super::{PackIndexLayout, PackIndexVersion};
    use std::cell::{Cell, RefCell};

    thread_local! {
        static V2_OFF32_LOOKUP_READS: Cell<usize> = const { Cell::new(0) };
        static V2_LARGE_OFFSET_LOOKUP_READS: Cell<usize> = const { Cell::new(0) };
        static ACTIVE_LOOKUP: RefCell<Option<ActiveLookup>> = const { RefCell::new(None) };
    }

    #[derive(Clone)]
    struct ActiveLookup {
        storage_ptr: *const u8,
        storage_len: usize,
        layout: PackIndexLayout,
    }

    pub(crate) struct ActiveGuard;

    impl ActiveGuard {
        pub(crate) fn enter(storage: &[u8], layout: &PackIndexLayout) -> Self {
            ACTIVE_LOOKUP.with(|c| {
                *c.borrow_mut() = Some(ActiveLookup {
                    storage_ptr: storage.as_ptr(),
                    storage_len: storage.len(),
                    layout: layout.clone(),
                });
            });
            Self
        }
    }

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            ACTIVE_LOOKUP.with(|c| *c.borrow_mut() = None);
        }
    }

    fn storage_matches(bytes: &[u8], active: &ActiveLookup) -> bool {
        bytes.as_ptr() == active.storage_ptr && bytes.len() == active.storage_len
    }

    pub(crate) fn note_storage_u32_read(bytes: &[u8], start: usize) {
        ACTIVE_LOOKUP.with(|c| {
            let active = c.borrow();
            let Some(active) = active.as_ref() else {
                return;
            };
            if !storage_matches(bytes, active) || active.layout.version != PackIndexVersion::V2 {
                return;
            }
            let table_end = active
                .layout
                .off32_base
                .saturating_add(active.layout.count.saturating_mul(4));
            if start >= active.layout.off32_base && start.saturating_add(4) <= table_end {
                V2_OFF32_LOOKUP_READS.with(|reads| {
                    reads.set(reads.get().saturating_add(1));
                });
            }
        });
    }

    pub(crate) fn note_storage_u64_read(bytes: &[u8], start: usize) {
        ACTIVE_LOOKUP.with(|c| {
            let active = c.borrow();
            let Some(active) = active.as_ref() else {
                return;
            };
            if !storage_matches(bytes, active) || active.layout.version != PackIndexVersion::V2 {
                return;
            }
            let table_end = active
                .layout
                .large_off_base
                .saturating_add(active.layout.large_off_count.saturating_mul(8));
            if start >= active.layout.large_off_base && start.saturating_add(8) <= table_end {
                V2_LARGE_OFFSET_LOOKUP_READS.with(|reads| {
                    reads.set(reads.get().saturating_add(1));
                });
            }
        });
    }

    pub(crate) fn take_v2_off32_lookup_reads() -> usize {
        V2_OFF32_LOOKUP_READS.with(|c| c.replace(0))
    }

    pub(crate) fn take_v2_large_offset_lookup_reads() -> usize {
        V2_LARGE_OFFSET_LOOKUP_READS.with(|c| c.replace(0))
    }
}

/// Minimum bytes for a v1 fanout table (256 × u32).
const IDX_MIN_LEN: u64 = 256 * 4;

/// Raw bytes backing a parsed pack index (memory-mapped or owned).
#[derive(Debug, Clone)]
struct PackIndexStorage(Arc<PackData>);

impl Deref for PackIndexStorage {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.0.deref()
    }
}

/// Version-1 (legacy) or version-2 pack index on-disk layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackIndexVersion {
    V1,
    V2,
}

/// Byte offsets of tables inside [`PackIndexStorage`].
#[derive(Debug, Clone)]
struct PackIndexLayout {
    version: PackIndexVersion,
    hash_bytes: usize,
    count: usize,
    oid_base: usize,
    crc_base: usize,
    off32_base: usize,
    large_off_base: usize,
    large_off_count: usize,
}

/// Parsed pack index with fanout-accelerated OID lookup and in-place table reads.
#[derive(Debug, Clone)]
pub struct PackIndex {
    /// Absolute path to the `.idx` file.
    pub idx_path: PathBuf,
    /// Absolute path to the `.pack` file.
    pub pack_path: PathBuf,
    storage: PackIndexStorage,
    layout: PackIndexLayout,
    /// 256-entry fanout: cumulative count of objects with first OID byte `<= b`.
    pub fanout: [u32; 256],
    /// Sibling `pack-*.promisor` marker was present when this index was prepared.
    pub is_promisor: bool,
    /// Sibling `pack-*.mtimes` marker was present when this index was prepared (cruft pack).
    pub is_cruft: bool,
    offset_lookup: OffsetLookupCache,
}

/// Borrowed view of one row in a pack index.
#[derive(Debug, Clone, Copy)]
pub struct PackIndexEntryRef<'a> {
    index: &'a PackIndex,
    position: usize,
}

impl<'a> PackIndexEntryRef<'a> {
    /// Object id bytes (`20` for SHA-1, `32` for SHA-256).
    #[must_use]
    pub fn oid(&self) -> &'a [u8] {
        self.index.oid_at(self.position)
    }

    /// Byte offset of the object in the corresponding `.pack`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::ObjectError::Corrupt`] when the index row encodes an invalid pack offset.
    pub fn offset(&self) -> Result<u64> {
        self.index.offset_at(self.position)
    }

    /// CRC32 of packed entry bytes (v2 only).
    #[must_use]
    pub fn crc32(&self) -> Option<u32> {
        self.index.crc32_at(self.position)
    }
}

/// Owned pack index row (collect from [`PackIndex::iter`] when needed).
#[derive(Debug, Clone)]
pub struct PackIndexEntry {
    /// Raw object identifier (`20` bytes for SHA-1, `32` for SHA-256).
    pub oid: Vec<u8>,
    /// Byte offset of the object in the corresponding `.pack`.
    pub offset: u64,
    /// CRC32 of the raw packed entry bytes (header + payload), from the v2 index CRC table.
    pub crc32: Option<u32>,
}

impl TryFrom<PackIndexEntryRef<'_>> for PackIndexEntry {
    type Error = Error;

    fn try_from(r: PackIndexEntryRef<'_>) -> Result<Self> {
        Ok(Self {
            oid: r.oid().to_vec(),
            offset: r.offset()?,
            crc32: r.crc32(),
        })
    }
}

/// Iterator over index rows in OID sort order.
pub struct PackIndexIter<'a> {
    index: &'a PackIndex,
    next: usize,
}

impl<'a> Iterator for PackIndexIter<'a> {
    type Item = PackIndexEntryRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.index.len() {
            return None;
        }
        let pos = self.next;
        self.next += 1;
        Some(PackIndexEntryRef {
            index: self.index,
            position: pos,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.index.len().saturating_sub(self.next);
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for PackIndexIter<'_> {}

impl PackIndex {
    /// Number of objects in this index.
    #[must_use]
    pub fn len(&self) -> usize {
        self.layout.count
    }

    /// Whether this index contains no objects.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layout.count == 0
    }

    /// OID width in bytes (`20` for SHA-1, `32` for SHA-256).
    #[must_use]
    pub fn hash_bytes(&self) -> usize {
        self.layout.hash_bytes
    }

    /// OID bytes at sorted position `i`.
    #[must_use]
    pub fn oid_at(&self, i: usize) -> &[u8] {
        debug_assert!(i < self.layout.count);
        let start = match self.layout.version {
            PackIndexVersion::V1 => {
                let record = 4 + self.layout.hash_bytes;
                self.layout.oid_base + i * record + 4
            }
            PackIndexVersion::V2 => self.layout.oid_base + i * self.layout.hash_bytes,
        };
        let end = start + self.layout.hash_bytes;
        &self.storage[start..end]
    }

    /// Pack byte offset at sorted position `i`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::ObjectError::Corrupt`] when offset tables are malformed (including lazy-open
    /// indexes that skipped full verification).
    pub fn offset_at(&self, i: usize) -> Result<u64> {
        if i >= self.layout.count {
            return Err(Error::Object(ObjectError::Corrupt {
                detail: format!("index row {i} out of range in {}", self.idx_path.display()),
            }));
        }
        #[cfg(test)]
        let _offset_lookup_probe = probe::ActiveGuard::enter(&self.storage, &self.layout);
        match self.layout.version {
            PackIndexVersion::V1 => {
                let start = self.layout.oid_base + i * (4 + self.layout.hash_bytes);
                Ok(read_u32_be_slice(&self.storage, start) as u64)
            }
            PackIndexVersion::V2 => {
                let start = self.layout.off32_base + i * 4;
                let raw = read_u32_be_slice(&self.storage, start);
                self.decode_v2_offset_at(i, raw)
            }
        }
    }

    fn decode_v2_offset_at(&self, _row: usize, raw: u32) -> Result<u64> {
        if (raw & 0x8000_0000) == 0 {
            return Ok(u64::from(raw));
        }
        let slot = (raw & 0x7fff_ffff) as usize;
        if slot >= self.layout.large_off_count {
            return Err(Error::Object(ObjectError::Corrupt {
                detail: format!(
                    "large offset slot {slot} out of range ({} slots) in {}",
                    self.layout.large_off_count,
                    self.idx_path.display()
                ),
            }));
        }
        let loff = self.layout.large_off_base + slot * 8;
        let trailer = self.layout.hash_bytes * 2;
        if loff + 8 > self.storage.len().saturating_sub(trailer) {
            return Err(Error::Object(ObjectError::Corrupt {
                detail: format!(
                    "truncated large offset table in {}",
                    self.idx_path.display()
                ),
            }));
        }
        Ok(read_u64_be_slice(&self.storage, loff))
    }

    /// CRC32 at sorted position `i` (`None` for version-1 indexes).
    #[must_use]
    pub fn crc32_at(&self, i: usize) -> Option<u32> {
        debug_assert!(i < self.layout.count);
        if self.layout.version != PackIndexVersion::V2 {
            return None;
        }
        let start = self.layout.crc_base + i * 4;
        Some(read_u32_be_slice(&self.storage, start))
    }

    /// Sorted-table position for `oid`, or `None` when absent or hash width mismatches.
    #[must_use]
    pub fn find_position(&self, oid: &ObjectId) -> Option<usize> {
        let needle = oid.as_bytes();
        if needle.len() != self.layout.hash_bytes {
            return None;
        }
        let first = needle[0] as usize;
        let lo = if first == 0 {
            0
        } else {
            self.fanout[first - 1] as usize
        };
        let hi = self.fanout[first] as usize;
        if lo >= hi || hi > self.layout.count {
            return None;
        }
        self.find_position_in_bucket(lo, hi, needle)
    }

    /// Pack byte offset for `oid`, if present.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::ObjectError::Corrupt`] when the matching row encodes an invalid offset.
    pub fn find_offset(&self, oid: &ObjectId) -> Result<Option<u64>> {
        match self.find_position(oid) {
            Some(i) => Ok(Some(self.offset_at(i)?)),
            None => Ok(None),
        }
    }

    /// Like [`Self::find_offset`] but optimized for monotonically non-decreasing `oid` probes.
    ///
    /// Updates `cursor` to the matching row on success. When the probe regresses (out-of-order
    /// input), falls back to fanout + binary search and resets `cursor`.
    pub fn find_offset_monotonic(&self, oid: &ObjectId, cursor: &mut usize) -> Result<Option<u64>> {
        const FORWARD_SCAN_MAX: usize = 128;
        let needle = oid.as_bytes();
        if needle.len() != self.layout.hash_bytes {
            return Ok(None);
        }
        let len = self.len();
        if len == 0 {
            return Ok(None);
        }
        if *cursor >= len {
            *cursor = 0;
        }
        if *cursor < len && compare_oid_bytes(self.oid_at(*cursor), needle) == Ordering::Greater {
            if let Some(pos) = self.find_position(oid) {
                *cursor = pos;
                return Ok(Some(self.offset_at(pos)?));
            }
            return Ok(None);
        }
        let mut pos = *cursor;
        let scan_start = pos;
        // Probes that jump past the scan window (walk order over a large pack) would compare
        // every row in it and fault in index pages a binary search never touches.
        let window_last = (scan_start + FORWARD_SCAN_MAX).min(len) - 1;
        if compare_oid_bytes(self.oid_at(window_last), needle) == Ordering::Less {
            if let Some(found) = self.find_position(oid) {
                *cursor = found;
                return Ok(Some(self.offset_at(found)?));
            }
            return Ok(None);
        }
        while pos < len && pos - scan_start < FORWARD_SCAN_MAX {
            match compare_oid_bytes(self.oid_at(pos), needle) {
                Ordering::Less => pos += 1,
                Ordering::Equal => {
                    *cursor = pos;
                    return Ok(Some(self.offset_at(pos)?));
                }
                Ordering::Greater => return Ok(None),
            }
        }
        if pos < len {
            if let Some(found) = self.find_position(oid) {
                *cursor = found;
                return Ok(Some(self.offset_at(found)?));
            }
            return Ok(None);
        }
        Ok(None)
    }
    /// Whether this pack index contains the given OID.
    pub fn contains(&self, oid: &ObjectId) -> Result<bool> {
        Ok(self.find_offset(oid)?.is_some())
    }

    /// Iterate rows in OID sort order.
    pub fn iter(&self) -> PackIndexIter<'_> {
        PackIndexIter {
            index: self,
            next: 0,
        }
    }

    /// Smallest pack offset strictly greater than `entry_offset`, capped at `pack_end`.
    ///
    /// Uses the cached offset-sorted table, so repeated calls cost a binary search each.
    ///
    /// # Errors
    ///
    /// Returns an error when the index has a malformed large-offset entry.
    pub fn next_pack_offset_after(&self, entry_offset: u64, pack_end: u64) -> Result<u64> {
        self.with_sorted_offsets(|pairs| {
            let next = pairs.partition_point(|p| p.0 <= entry_offset);
            pairs
                .get(next)
                .map_or(pack_end, |&(off, _)| off.min(pack_end))
        })
    }

    /// Run `f` over the `(pack offset, index row)` pair of every object, sorted by
    /// offset, for scans that visit a pack's entries in storage order.
    ///
    /// `f` must not call this index's offset lookups
    /// ([`Self::find_position_by_offset_sorted`], [`Self::next_pack_offset_after`],
    /// [`Self::crc32_for_pack_offset`]): they share the table's lock.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::ObjectError::Corrupt`] when the index has a malformed large-offset entry.
    pub(crate) fn with_offset_order<R>(&self, f: impl FnOnce(&[(u64, u32)]) -> R) -> Result<R> {
        self.with_sorted_offsets(f)
    }

    /// Run `f` over `(pack offset, index row)` pairs sorted by offset, building and
    /// caching the table on first use.
    ///
    /// The table is decoded from the `.rev` sidecar when one is present and valid
    /// (checksummed once, no sort), and otherwise built by sorting the index rows.
    fn with_sorted_offsets<R>(&self, f: impl FnOnce(&[(u64, u32)]) -> R) -> Result<R> {
        let mut guard = self.offset_lookup.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pairs) = guard.as_deref() {
            return Ok(f(pairs));
        }
        let pairs = match self.sorted_offsets_from_rev()? {
            Some(pairs) => pairs,
            None => {
                let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(self.len());
                for i in 0..self.len() {
                    pairs.push((self.offset_at(i)?, i as u32));
                }
                pairs.sort_unstable_by_key(|p| p.0);
                pairs
            }
        };
        Ok(f(guard.insert(pairs)))
    }

    /// Offset-sorted `(pack offset, index row)` pairs from the `.rev` sidecar.
    ///
    /// Returns `None` when there is no sidecar, it fails validation, or its order
    /// does not match the offsets in this index.
    fn sorted_offsets_from_rev(&self) -> Result<Option<Vec<(u64, u32)>>> {
        let rev_path = crate::pack_rev::rev_path_for_index(&self.idx_path);
        let Ok(data) = PackData::open_with_min_len(&rev_path, 12) else {
            return Ok(None);
        };
        let Some(rows) = crate::pack_rev::try_rev_positions_in_pack_order(&data, self.len()) else {
            return Ok(None);
        };
        let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(rows.len());
        for row in rows {
            let offset = self.offset_at(row as usize)?;
            if pairs.last().is_some_and(|&(prev, _)| prev >= offset) {
                return Ok(None);
            }
            pairs.push((offset, row));
        }
        Ok(Some(pairs))
    }

    /// CRC32 for the index row at `entry_offset`, if any.
    pub fn crc32_for_pack_offset(&self, entry_offset: u64) -> Result<Option<u32>> {
        Ok(match self.find_position_by_offset_sorted(entry_offset)? {
            Some(i) => self.crc32_at(i),
            None => None,
        })
    }

    /// Copy with promisor/cruft sidecar flags refreshed from disk markers.
    #[must_use]
    pub(crate) fn with_sidecar_flags(&self, is_promisor: bool, is_cruft: bool) -> Self {
        let mut next = self.clone();
        next.is_promisor = is_promisor;
        next.is_cruft = is_cruft;
        next
    }

    /// Index row position of the object stored at pack byte `offset`.
    ///
    /// Uses an offset-sorted table that is built once per index (from the `.rev`
    /// sidecar when present) and shared by clones, so each lookup is a binary search.
    ///
    /// Returns `Ok(None)` when no object starts at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::ObjectError::Corrupt`] when the index has a malformed large-offset entry.
    pub fn find_position_by_offset_sorted(&self, offset: u64) -> Result<Option<usize>> {
        self.with_sorted_offsets(|pairs| {
            pairs
                .binary_search_by_key(&offset, |p| p.0)
                .ok()
                .map(|i| pairs[i].1 as usize)
        })
    }

    fn find_position_in_bucket(
        &self,
        mut lo: usize,
        mut hi: usize,
        needle: &[u8],
    ) -> Option<usize> {
        if hi - lo < 64 {
            return self.binary_search(lo, hi, needle);
        }

        // Predict a row without touching either end of the mapped OID table: those extra
        // probes otherwise fault in unrelated pages on short, scattered reads.
        let guess = bucket_guess(lo, hi, needle);
        let mut step = 1usize;
        match compare_oid_bytes(self.oid_at(guess), needle) {
            Ordering::Equal => return Some(guess),
            Ordering::Less => {
                lo = guess + 1;
                while lo < hi {
                    let pos = guess.saturating_add(step).min(hi - 1);
                    match compare_oid_bytes(self.oid_at(pos), needle) {
                        Ordering::Equal => return Some(pos),
                        Ordering::Greater => {
                            hi = pos;
                            break;
                        }
                        Ordering::Less => lo = pos + 1,
                    }
                    step = step.saturating_mul(2);
                }
            }
            Ordering::Greater => {
                hi = guess;
                while lo < hi {
                    let pos = guess.saturating_sub(step).max(lo);
                    match compare_oid_bytes(self.oid_at(pos), needle) {
                        Ordering::Equal => return Some(pos),
                        Ordering::Less => {
                            lo = pos + 1;
                            break;
                        }
                        Ordering::Greater => hi = pos,
                    }
                    step = step.saturating_mul(2);
                }
            }
        }
        // Exponential bracketing followed by binary search stays logarithmic even
        // for clustered, nonuniform hashes or many OIDs sharing the same prefix.
        self.binary_search(lo, hi, needle)
    }

    fn binary_search(&self, mut lo: usize, mut hi: usize, needle: &[u8]) -> Option<usize> {
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match compare_oid_bytes(self.oid_at(mid), needle) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// Start positioned-read lookups in this index ([`PackIndexRowReader`]).
    ///
    /// Returns `None` for version-1 and small indexes, off Unix, and when the file at
    /// [`Self::idx_path`] cannot be opened or no longer holds these bytes (its length or
    /// trailer checksums differ); look rows up through [`Self::find_offset`] then.
    pub(crate) fn row_reader(&self) -> Option<PackIndexRowReader<'_>> {
        if self.layout.version != PackIndexVersion::V2 || self.layout.count < ROW_READER_MIN_COUNT {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let file = std::fs::File::open(&self.idx_path).ok()?;
            let len = self.storage.len();
            if file.metadata().ok()?.len() != u64::try_from(len).ok()? {
                return None;
            }
            let trailer_len = self.layout.hash_bytes * 2;
            let trailer_start = len.checked_sub(trailer_len)?;
            let mut trailer = [0u8; 64];
            let trailer = trailer.get_mut(..trailer_len)?;
            file.read_exact_at(trailer, u64::try_from(trailer_start).ok()?)
                .ok()?;
            if *trailer != self.storage[trailer_start..] {
                return None;
            }
            Some(PackIndexRowReader {
                index: self,
                file,
                rows: Vec::new(),
            })
        }
        #[cfg(not(unix))]
        None
    }
}

/// Fewest objects an index needs before [`PackIndex::row_reader`] reads its rows with
/// positioned reads; smaller tables cost little to keep resident.
const ROW_READER_MIN_COUNT: usize = 4096;

/// Object id rows [`PackIndexRowReader`] reads around its predicted row: wide enough that a
/// uniformly hashed bucket of a few thousand rows nearly always brackets the target.
const ROW_READER_WINDOW: usize = 128;

/// Pack index lookups that read the rows they compare with positioned reads from the index
/// file instead of through its mapping ([`PackIndex::row_reader`]).
///
/// A batch of lookups for scattered objects, such as the tips of every ref in a large
/// repository, touches a page or two of the mapped object id table per object, and the kernel
/// faults a window of neighbouring pages in with each: a few hundred lookups keep most of a
/// large index resident. Reading a window of rows copies a few kilobytes per lookup instead.
/// The matching offset row is still read through the mapping: that table is a fifth the size
/// of the object id table, and a second read per lookup would cost more than it saves.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct PackIndexRowReader<'a> {
    index: &'a PackIndex,
    file: std::fs::File,
    rows: Vec<u8>,
}

impl PackIndexRowReader<'_> {
    /// Same result as [`PackIndex::find_offset`].
    ///
    /// Falls back to the mapped table when the rows read do not settle the lookup (an
    /// unusually skewed bucket, a failed read).
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::ObjectError::Corrupt`] when the matching row encodes an invalid offset.
    pub(crate) fn find_offset(&mut self, oid: &ObjectId) -> Result<Option<u64>> {
        let index = self.index;
        let needle = oid.as_bytes();
        let hash_bytes = index.layout.hash_bytes;
        if needle.len() != hash_bytes {
            return Ok(None);
        }
        let first = usize::from(needle[0]);
        let lo = if first == 0 {
            0
        } else {
            index.fanout[first - 1] as usize
        };
        let hi = index.fanout[first] as usize;
        if lo >= hi || hi > index.layout.count {
            return Ok(None);
        }
        let (start, end) = if hi - lo <= ROW_READER_WINDOW {
            (lo, hi)
        } else {
            let guess = bucket_guess(lo, hi, needle);
            let start = guess
                .saturating_sub(ROW_READER_WINDOW / 2)
                .clamp(lo, hi - ROW_READER_WINDOW);
            (start, start + ROW_READER_WINDOW)
        };
        let rows_at = index.layout.oid_base + start * hash_bytes;
        let Some(rows) = self.read(rows_at, (end - start) * hash_bytes) else {
            return index.find_offset(oid);
        };
        match search_rows(rows, hash_bytes, needle) {
            Ok(row) => index.offset_at(start + row).map(Some),
            Err(0) if start > lo => index.find_offset(oid),
            Err(row) if row == end - start && end < hi => index.find_offset(oid),
            Err(_) => Ok(None),
        }
    }

    /// Read `len` bytes at `offset` of the index file into the reused buffer.
    #[cfg(unix)]
    fn read(&mut self, offset: usize, len: usize) -> Option<&[u8]> {
        use std::os::unix::fs::FileExt;
        self.rows.resize(len, 0);
        self.file
            .read_exact_at(&mut self.rows, u64::try_from(offset).ok()?)
            .ok()?;
        Some(&self.rows)
    }

    #[cfg(not(unix))]
    fn read(&mut self, _offset: usize, _len: usize) -> Option<&[u8]> {
        None
    }
}

/// Binary search of `needle` in `rows`, sorted object ids of `hash_bytes` each: `Ok` with
/// its row, or `Err` with the row it would be inserted at.
fn search_rows(rows: &[u8], hash_bytes: usize, needle: &[u8]) -> std::result::Result<usize, usize> {
    let mut below = 0usize;
    let mut above = rows.len() / hash_bytes;
    while below < above {
        let mid = below + (above - below) / 2;
        match compare_oid_bytes(&rows[mid * hash_bytes..(mid + 1) * hash_bytes], needle) {
            Ordering::Less => below = mid + 1,
            Ordering::Greater => above = mid,
            Ordering::Equal => return Ok(mid),
        }
    }
    Err(below)
}

/// Predicted row of `needle` in the fanout bucket `lo..hi`, from the three bytes after its
/// first: hashes spread evenly within a bucket.
fn bucket_guess(lo: usize, hi: usize, needle: &[u8]) -> usize {
    let fraction = u32::from_be_bytes([0, needle[1], needle[2], needle[3]]);
    lo + ((u64::from(fraction) * (hi - lo) as u64) >> 24) as usize
}

/// Lexicographic compare for fixed-width object ids (hot path for pack index search).
#[inline]
fn compare_oid_bytes(a: &[u8], b: &[u8]) -> Ordering {
    if a.len() == 20 && b.len() == 20 {
        let a0 = u64::from_be_bytes([a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]]);
        let b0 = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        if a0 != b0 {
            return a0.cmp(&b0);
        }
        let a1 = u64::from_be_bytes([a[8], a[9], a[10], a[11], a[12], a[13], a[14], a[15]]);
        let b1 = u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
        if a1 != b1 {
            return a1.cmp(&b1);
        }
        let a2 = u32::from_be_bytes([a[16], a[17], a[18], a[19]]);
        let b2 = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
        return a2.cmp(&b2);
    }
    a.cmp(b)
}

/// Leading OID bytes for interpolation probing (8 bytes — fits in `u64` without overflow).
const OID_INTERP_PREFIX_LEN: usize = 8;

pub(crate) fn oid_interp_prefix_u64(oid: &[u8]) -> u64 {
    let take = oid.len().min(OID_INTERP_PREFIX_LEN);
    let mut v = 0u64;
    for &b in &oid[..take] {
        v = (v << 8) | u64::from(b);
    }
    for _ in take..OID_INTERP_PREFIX_LEN {
        v <<= 8;
    }
    v
}

/// True when `entry` stores a SHA-1 OID matching `oid` (SHA-256 pack entries are ignored).
#[must_use]
pub fn pack_index_entry_matches_sha1_oid(entry: &PackIndexEntryRef<'_>, oid: &ObjectId) -> bool {
    entry.oid().len() == 20 && entry.oid() == oid.as_bytes()
}

/// Compute fanout from a sorted OID list (used when writing v1 indexes in tests).
#[must_use]
pub fn compute_fanout_from_oid_slices(entries: &[&[u8]]) -> [u32; 256] {
    let mut fanout = [0u32; 256];
    let mut idx = 0usize;
    for byte in 0u32..256 {
        let needle = byte as u8;
        while idx < entries.len() && entries[idx].first().copied().unwrap_or(0) <= needle {
            idx += 1;
        }
        fanout[byte as usize] = u32::try_from(idx).unwrap_or(u32::MAX);
    }
    fanout
}

/// Compute the 256-entry fanout from owned entries (legacy helper for tests).
#[must_use]
pub fn compute_fanout_from_entries(entries: &[PackIndexEntry]) -> [u32; 256] {
    let slices: Vec<&[u8]> = entries.iter().map(|e| e.oid.as_slice()).collect();
    compute_fanout_from_oid_slices(&slices)
}

/// Parse pack index bytes (v1 or v2). When `verify` is true, check the trailing checksum.
pub fn parse_pack_index_bytes(idx_path: &Path, bytes: Vec<u8>, verify: bool) -> Result<PackIndex> {
    if bytes.len() < 8 {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("index file {} is too small", idx_path.display()),
        }));
    }
    let storage = PackIndexStorage(PackData::from_owned(bytes));
    parse_pack_index_storage(idx_path, &storage, verify)
}

/// Memory-map or read a pack index from disk and parse it (lazy structural checks when `verify` is false).
///
/// # Errors
///
/// Returns [`Error::Io`] or [`crate::error::ObjectError::Corrupt`] on failure, and
/// [`crate::error::ObjectError::PackIndexChecksumMismatch`] when `verify` is set and the trailer is wrong.
pub fn open_pack_index_file(idx_path: &Path, verify: bool) -> Result<PackIndex> {
    let storage = PackIndexStorage(PackData::open_with_min_len(idx_path, IDX_MIN_LEN)?);
    parse_pack_index_storage(idx_path, &storage, verify)
}

fn parse_pack_index_storage(
    idx_path: &Path,
    storage: &PackIndexStorage,
    verify: bool,
) -> Result<PackIndex> {
    if storage.len() < 8 {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("index file {} is too small", idx_path.display()),
        }));
    }
    let magic = &storage[0..4];
    if magic == [0xff, b't', b'O', b'c'] {
        read_pack_index_v2(idx_path, storage, verify)
    } else {
        read_pack_index_v1(idx_path, storage, verify)
    }
}

fn read_pack_index_v1(
    idx_path: &Path,
    storage: &PackIndexStorage,
    verify: bool,
) -> Result<PackIndex> {
    let bytes = storage.deref();
    let mut pos = 0usize;
    if bytes.len() < 256 * 4 + 20 {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("index file {} is too small", idx_path.display()),
        }));
    }
    let mut fanout = [0u32; 256];
    for slot in &mut fanout {
        *slot = read_u32_be(bytes, &mut pos)?;
    }
    check_fanout_monotonic(&fanout, idx_path)?;
    let object_count = fanout[255] as usize;
    let record_size = 4 + 20;
    let need = pos
        .saturating_add(object_count.saturating_mul(record_size))
        .saturating_add(20);
    if bytes.len() < need {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("truncated idx file {}", idx_path.display()),
        }));
    }
    let oid_base = pos;
    if verify {
        for i in 0..object_count {
            let off_start = oid_base + i * record_size;
            let oid_start = off_start + 4;
            if i > 0 {
                let prev_start = oid_base + (i - 1) * record_size + 4;
                if bytes[prev_start..prev_start + 20] > bytes[oid_start..oid_start + 20] {
                    return Err(Error::Object(ObjectError::Corrupt {
                        detail: format!("oid lookup out of order in {}", idx_path.display()),
                    }));
                }
            }
        }
    }
    if verify {
        verify_idx_trailing_checksum(idx_path, bytes, 20)?;
    }
    let mut pack_path = idx_path.to_path_buf();
    pack_path.set_extension("pack");
    Ok(PackIndex {
        idx_path: idx_path.to_path_buf(),
        pack_path,
        storage: storage.clone(),
        layout: PackIndexLayout {
            version: PackIndexVersion::V1,
            hash_bytes: 20,
            count: object_count,
            oid_base,
            crc_base: 0,
            off32_base: 0,
            large_off_base: 0,
            large_off_count: 0,
        },
        fanout,
        is_promisor: false,
        is_cruft: false,
        offset_lookup: Arc::new(Mutex::new(None)),
    })
}

fn read_pack_index_v2(
    idx_path: &Path,
    storage: &PackIndexStorage,
    verify: bool,
) -> Result<PackIndex> {
    let bytes = storage.deref();
    if bytes.len() < 8 + 256 * 4 + 40 {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("index file {} is too small", idx_path.display()),
        }));
    }
    let mut pos = 4usize;
    let version = read_u32_be(bytes, &mut pos)?;
    if version != 2 {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!(
                "unsupported idx version {version} in {}",
                idx_path.display()
            ),
        }));
    }
    let mut fanout = [0u32; 256];
    for slot in &mut fanout {
        *slot = read_u32_be(bytes, &mut pos)?;
    }
    check_fanout_monotonic(&fanout, idx_path)?;
    let object_count = fanout[255] as usize;
    let idx_file_len = bytes.len();
    let hash_bytes = detect_idx_hash_bytes_v2(idx_file_len, pos, object_count, idx_path)?;
    let oid_base = pos;
    let crc_base = oid_base + object_count * hash_bytes;
    let off32_base = crc_base + object_count * 4;
    let need = off32_base + object_count * 4;
    if bytes.len() < need {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("truncated idx file {}", idx_path.display()),
        }));
    }
    let large_off_base = off32_base + object_count * 4;
    let large_off_count = if verify {
        pos = off32_base;
        let mut count = 0usize;
        let mut next_large = 0usize;
        for i in 0..object_count {
            let v = read_u32_be(bytes, &mut pos)?;
            if (v & 0x8000_0000) != 0 {
                let slot = (v & 0x7fff_ffff) as usize;
                if slot != next_large {
                    return Err(Error::Object(ObjectError::Corrupt {
                        detail: format!(
                            "inconsistent 64b offset index at entry {i} in {}",
                            idx_path.display()
                        ),
                    }));
                }
                next_large += 1;
                count += 1;
            }
        }
        count
    } else {
        let tail = hash_bytes * 2;
        if bytes.len() < large_off_base + tail {
            return Err(Error::Object(ObjectError::Corrupt {
                detail: format!("truncated idx file {}", idx_path.display()),
            }));
        }
        (bytes.len() - large_off_base - tail) / 8
    };
    if bytes.len() < large_off_base + large_off_count * 8 + 2 * hash_bytes {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("truncated large offset table in {}", idx_path.display()),
        }));
    }
    if verify {
        for i in 0..object_count {
            let start = oid_base + i * hash_bytes;
            if i > 0 {
                let prev = oid_base + (i - 1) * hash_bytes;
                if bytes[prev..prev + hash_bytes] > bytes[start..start + hash_bytes] {
                    return Err(Error::Object(ObjectError::Corrupt {
                        detail: format!("oid lookup out of order in {}", idx_path.display()),
                    }));
                }
            }
        }
    }
    if verify {
        verify_idx_trailing_checksum(idx_path, bytes, hash_bytes)?;
    }
    let mut pack_path = idx_path.to_path_buf();
    pack_path.set_extension("pack");
    Ok(PackIndex {
        idx_path: idx_path.to_path_buf(),
        pack_path,
        storage: storage.clone(),
        layout: PackIndexLayout {
            version: PackIndexVersion::V2,
            hash_bytes,
            count: object_count,
            oid_base,
            crc_base,
            off32_base,
            large_off_base,
            large_off_count,
        },
        fanout,
        is_promisor: false,
        is_cruft: false,
        offset_lookup: Arc::new(Mutex::new(None)),
    })
}

fn verify_idx_trailing_checksum(idx_path: &Path, bytes: &[u8], hash_bytes: usize) -> Result<()> {
    let Some(algo) = HashAlgo::from_len(hash_bytes) else {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: format!("unsupported index hash width {hash_bytes}"),
        }));
    };
    verify_trailer(algo, bytes).map_err(|mismatch| {
        Error::Object(ObjectError::PackIndexChecksumMismatch {
            path: idx_path.to_path_buf(),
            mismatch,
        })
    })
}

fn check_fanout_monotonic(fanout: &[u32; 256], idx_path: &Path) -> Result<()> {
    let mut prev = 0u32;
    for &n in fanout {
        if n < prev {
            return Err(Error::Object(ObjectError::Corrupt {
                detail: format!("non-monotonic index {}", idx_path.display()),
            }));
        }
        prev = n;
    }
    Ok(())
}

fn detect_idx_hash_bytes_v2(
    idx_file_len: usize,
    fanout_end: usize,
    object_count: usize,
    idx_path: &Path,
) -> Result<usize> {
    if object_count == 0 {
        let sha1_len = fanout_end.saturating_add(2 * 20);
        let sha256_len = fanout_end.saturating_add(2 * 32);
        return match idx_file_len {
            n if n == sha1_len => Ok(20),
            n if n == sha256_len => Ok(32),
            _ => Err(Error::Object(ObjectError::Corrupt {
                detail: format!("wrong index v2 file size in {}", idx_path.display()),
            })),
        };
    }
    for &hb in &[20usize, 32] {
        let fixed = fanout_end
            .saturating_add(object_count.saturating_mul(hb + 4 + 4))
            .saturating_add(2 * hb);
        if idx_file_len < fixed {
            continue;
        }
        let extra = idx_file_len - fixed;
        if !extra.is_multiple_of(8) {
            continue;
        }
        if extra / 8 > object_count {
            continue;
        }
        return Ok(hb);
    }
    Err(Error::Object(ObjectError::Corrupt {
        detail: format!("wrong index v2 file size in {}", idx_path.display()),
    }))
}

fn read_u32_be_slice(bytes: &[u8], start: usize) -> u32 {
    #[cfg(test)]
    probe::note_storage_u32_read(bytes, start);
    u32::from_be_bytes([
        bytes[start],
        bytes[start + 1],
        bytes[start + 2],
        bytes[start + 3],
    ])
}

fn read_u64_be_slice(bytes: &[u8], start: usize) -> u64 {
    #[cfg(test)]
    probe::note_storage_u64_read(bytes, start);
    u64::from_be_bytes([
        bytes[start],
        bytes[start + 1],
        bytes[start + 2],
        bytes[start + 3],
        bytes[start + 4],
        bytes[start + 5],
        bytes[start + 6],
        bytes[start + 7],
    ])
}

fn read_u32_be(bytes: &[u8], pos: &mut usize) -> Result<u32> {
    if bytes.len() < *pos + 4 {
        return Err(Error::Object(ObjectError::Corrupt {
            detail: "unexpected end of idx while reading u32".to_owned(),
        }));
    }
    let v = u32::from_be_bytes(bytes[*pos..*pos + 4].try_into().map_err(|_| {
        Error::Object(ObjectError::Corrupt {
            detail: "failed to parse u32".to_owned(),
        })
    })?);
    *pos += 4;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::ObjectId;

    /// Deterministic, evenly spread object ids.
    fn spread_oids(count: usize, seed: u64) -> Vec<ObjectId> {
        let mut state = seed | 1;
        (0..count)
            .map(|_| {
                let mut bytes = [0u8; 20];
                for chunk in bytes.chunks_mut(8) {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let word = state.to_be_bytes();
                    chunk.copy_from_slice(&word[..chunk.len()]);
                }
                ObjectId::from_bytes(&bytes).unwrap()
            })
            .collect()
    }

    fn v2_lookup_off32_reads(index: &PackIndex, row: usize) -> usize {
        let _ = probe::take_v2_off32_lookup_reads();
        let _ = probe::take_v2_large_offset_lookup_reads();
        let _ = index.offset_at(row).expect("lookup");
        probe::take_v2_off32_lookup_reads()
    }

    fn v2_lookup_large_offset_reads(index: &PackIndex, row: usize) -> usize {
        let _ = probe::take_v2_off32_lookup_reads();
        let _ = probe::take_v2_large_offset_lookup_reads();
        let _ = index.offset_at(row).expect("lookup");
        probe::take_v2_large_offset_lookup_reads()
    }

    fn write_v2_index(path: &Path, oids: &[ObjectId]) -> PackIndex {
        let entries: Vec<(ObjectId, u64, u32)> = oids
            .iter()
            .enumerate()
            .map(|(i, oid)| {
                // Every hundredth object sits past 2 GiB, in the large offset table.
                let offset = if i % 100 == 7 {
                    (1u64 << 32) + i as u64
                } else {
                    12 + 31 * i as u64
                };
                (*oid, offset, 0)
            })
            .collect();
        crate::pack::write_v2_pack_index_from_trailer(path, &entries, &[0u8; 20], 20, None)
            .unwrap();
        crate::pack::read_pack_index(path).unwrap()
    }

    #[test]
    fn row_reader_finds_the_same_offsets_as_the_mapped_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let mut oids = spread_oids(ROW_READER_MIN_COUNT + 500, 0x9e37_79b9);
        // Hundreds of ids share the bytes the row prediction reads, so most of them sit
        // outside the window read around it and take the mapped fallback.
        for (i, oid) in spread_oids(600, 7).into_iter().enumerate() {
            let mut bytes = oid.as_bytes().to_vec();
            bytes[..4].copy_from_slice(&[0x7f, 0x80, 0, 0]);
            bytes[4..8].copy_from_slice(&u32::try_from(i).unwrap().to_be_bytes());
            oids.push(ObjectId::from_bytes(&bytes).unwrap());
        }
        let index = write_v2_index(&dir.path().join("pack-a.idx"), &oids);
        let mut reader = index.row_reader().expect("large v2 index");

        for oid in &oids {
            let mapped = index.find_offset(oid).unwrap();
            assert!(mapped.is_some(), "{oid}");
            assert_eq!(reader.find_offset(oid).unwrap(), mapped, "{oid}");
        }
        let mut absent = spread_oids(300, 0x51ed_270b);
        absent.extend((0..50u32).map(|i| {
            let mut bytes = [0x7fu8; 20];
            bytes[1..4].copy_from_slice(&[0x80, 0, 0]);
            bytes[4..8].copy_from_slice(&(i * 13 + 5).to_be_bytes());
            ObjectId::from_bytes(&bytes).unwrap()
        }));
        for oid in absent.iter().filter(|oid| !oids.contains(oid)) {
            assert_eq!(index.find_offset(oid).unwrap(), None, "{oid}");
            assert_eq!(reader.find_offset(oid).unwrap(), None, "{oid}");
        }
    }

    #[test]
    fn row_reader_declines_small_and_replaced_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let small = write_v2_index(
            &dir.path().join("pack-small.idx"),
            &spread_oids(ROW_READER_MIN_COUNT - 1, 3),
        );
        assert!(small.row_reader().is_none(), "small index");

        let path = dir.path().join("pack-b.idx");
        let index = write_v2_index(&path, &spread_oids(ROW_READER_MIN_COUNT, 5));
        assert!(index.row_reader().is_some());
        let replacement = dir.path().join("pack-b.idx.tmp");
        write_v2_index(&replacement, &spread_oids(ROW_READER_MIN_COUNT, 11));
        std::fs::rename(&replacement, &path).unwrap();
        assert!(
            index.row_reader().is_none(),
            "the file at the path no longer holds this index"
        );
    }

    #[test]
    fn pack_index_api_coverage_smoke() {
        let oid_a = vec![0x01u8; 20];
        let oid_b = vec![0x02u8; 20];
        let fanout = compute_fanout_from_oid_slices(&[&oid_a, &oid_b]);
        assert_eq!(fanout[1], 1);
        assert_eq!(fanout[2], 2);
    }

    #[test]
    fn find_position_empty_bucket() {
        let entries = vec![PackIndexEntry {
            oid: vec![0x05; 20],
            offset: 1,
            crc32: None,
        }];
        let fanout = compute_fanout_from_entries(&entries);
        let idx = PackIndex {
            idx_path: PathBuf::from("t.idx"),
            pack_path: PathBuf::from("t.pack"),
            storage: PackIndexStorage(PackData::from_owned(Vec::new())),
            layout: PackIndexLayout {
                version: PackIndexVersion::V1,
                hash_bytes: 20,
                count: 0,
                oid_base: 0,
                crc_base: 0,
                off32_base: 0,
                large_off_base: 0,
                large_off_count: 0,
            },
            fanout,
            is_promisor: false,
            is_cruft: false,
            offset_lookup: Arc::new(Mutex::new(None)),
        };
        let miss = ObjectId::from_bytes(&[0x06; 20]).unwrap();
        assert!(idx.find_position(&miss).is_none());
        let _ = idx.len();
        let _ = idx.is_empty();
        let _ = idx.hash_bytes();
        let _ = idx.iter().next();
    }

    fn build_v1_idx_bytes(entries: &[(Vec<u8>, u64)]) -> Vec<u8> {
        let mut sorted = entries.to_vec();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let slices: Vec<&[u8]> = sorted.iter().map(|(o, _)| o.as_slice()).collect();
        let fanout = compute_fanout_from_oid_slices(&slices);
        let mut body = Vec::new();
        for f in fanout {
            body.extend_from_slice(&f.to_be_bytes());
        }
        for (oid, off) in sorted {
            body.extend_from_slice(&(off as u32).to_be_bytes());
            body.extend_from_slice(&oid);
        }
        body.extend_from_slice(&crate::objects::HashAlgo::Sha1.checksum_digest(&body));
        body
    }

    #[test]
    fn find_position_large_fanout_bucket_sha1_v1_no_panic() {
        let mut rows = Vec::new();
        for i in 0..64u8 {
            let mut oid = vec![0x05u8; 20];
            oid[19] = i;
            rows.push((oid, u64::from(i) * 12 + 100));
        }
        let body = build_v1_idx_bytes(&rows);
        let idx =
            parse_pack_index_bytes(Path::new("big-v1.idx"), body, false).expect("parse v1 idx");
        assert_eq!(idx.len(), 64);
        for (oid, _) in &rows {
            let id = ObjectId::from_bytes(oid).expect("oid");
            assert!(
                idx.find_position(&id).is_some(),
                "missing {}",
                hex::encode(oid)
            );
        }
        let miss = ObjectId::from_bytes(&[0x06; 20]).unwrap();
        assert!(idx.find_position(&miss).is_none());
    }

    #[test]
    fn predicted_lookup_matches_sorted_oracle_across_index_layouts() {
        for hash_bytes in [20, 32] {
            // Include empty buckets, evenly spread hashes, and clusters at both extremes.
            let rows: Vec<_> = [0u8, 0x55, 0xfe, 0xff]
                .into_iter()
                .flat_map(|first| {
                    (0..1024u32).map(move |i| {
                        let mut bytes = vec![0; hash_bytes];
                        bytes[..4].copy_from_slice(&i.wrapping_mul(2_654_435_761).to_be_bytes());
                        bytes[0] = first;
                        bytes[hash_bytes - 4..].copy_from_slice(&(i * 2).to_be_bytes());
                        (bytes, 12 + u64::from(i) * 40)
                    })
                })
                .collect();
            assert_lookup_oracle(&rows, hash_bytes);
        }
    }

    #[test]
    fn predicted_lookup_handles_identical_prefixes_and_bucket_edges() {
        for hash_bytes in [20, 32] {
            for count in [0, 1, 63, 64, 65, 1025] {
                for prefix in [0, 0xff] {
                    let rows: Vec<_> = (0..count)
                        .map(|i: u32| {
                            let mut bytes = vec![prefix; hash_bytes];
                            bytes[hash_bytes - 4..].copy_from_slice(&(2 * i + 2).to_be_bytes());
                            (bytes, 12 + u64::from(i) * 40)
                        })
                        .collect();
                    assert_lookup_oracle(&rows, hash_bytes);
                }
            }
        }
    }

    fn assert_lookup_oracle(rows: &[(Vec<u8>, u64)], hash_bytes: usize) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("lookup.idx");
        let entries: Vec<_> = rows
            .iter()
            .map(|(bytes, offset)| (ObjectId::from_bytes(bytes).expect("oid"), *offset, 0))
            .collect();
        crate::pack::write_v2_pack_index_from_trailer(
            &path,
            &entries,
            &vec![0; hash_bytes],
            hash_bytes,
            None,
        )
        .expect("write v2");
        let mut indexes = vec![open_pack_index_file(&path, true).expect("v2")];
        if hash_bytes == 20 {
            indexes
                .push(parse_pack_index_bytes(&path, build_v1_idx_bytes(rows), true).expect("v1"));
        }
        let mut sorted: Vec<_> = entries.iter().map(|(oid, _, _)| *oid).collect();
        sorted.sort();
        let probes = sorted.iter().flat_map(|oid| {
            let mut missing = oid.as_bytes().to_vec();
            missing[hash_bytes - 1] ^= 1;
            [*oid, ObjectId::from_bytes(&missing).expect("nearby oid")]
        });
        let edges = (0..=255).flat_map(|first| {
            let mut low = vec![0; hash_bytes];
            low[0] = first;
            let mut high = vec![0xff; hash_bytes];
            high[0] = first;
            [
                ObjectId::from_bytes(&low).expect("low oid"),
                ObjectId::from_bytes(&high).expect("high oid"),
            ]
        });
        for probe in probes.chain(edges) {
            let expected = sorted.binary_search(&probe).ok();
            for index in &indexes {
                assert_eq!(index.find_position(&probe), expected, "probe {probe}");
            }
        }
    }

    #[test]
    fn find_offset_monotonic_matches_find_offset_for_any_probe_order() {
        // Enough rows that probes jump well past the forward-scan window.
        let rows: Vec<(Vec<u8>, u64)> = (0..1200u32)
            .map(|i| {
                let mut oid = vec![0u8; 20];
                oid[..4].copy_from_slice(&i.wrapping_mul(2_654_435_761).to_be_bytes());
                oid[19] = 1;
                (oid, 12 + u64::from(i) * 40)
            })
            .collect();
        let idx = parse_pack_index_bytes(Path::new("mono.idx"), build_v1_idx_bytes(&rows), false)
            .expect("parse v1 idx");
        let mut sorted: Vec<ObjectId> = rows
            .iter()
            .map(|(oid, _)| ObjectId::from_bytes(oid).expect("oid"))
            .collect();
        sorted.sort();
        let missing = |oid: &ObjectId| {
            let mut bytes = oid.as_bytes().to_vec();
            bytes[19] = 2;
            ObjectId::from_bytes(&bytes).expect("oid")
        };
        let mut probes: Vec<ObjectId> = Vec::new();
        probes.extend(sorted.iter().copied());
        probes.extend(sorted.iter().step_by(300).copied());
        probes.extend(sorted.iter().rev().step_by(7).copied());
        probes.extend(sorted.iter().step_by(11).map(missing));
        probes.extend(
            rows.iter()
                .map(|(oid, _)| ObjectId::from_bytes(oid).expect("oid")),
        );
        let mut cursor = 0usize;
        for probe in &probes {
            assert_eq!(
                idx.find_offset_monotonic(probe, &mut cursor)
                    .expect("monotonic"),
                idx.find_offset(probe).expect("binary search"),
                "probe {probe}"
            );
        }

        let empty = parse_pack_index_bytes(Path::new("empty.idx"), build_v1_idx_bytes(&[]), false)
            .expect("parse empty idx");
        let mut cursor = 5usize;
        assert_eq!(
            empty
                .find_offset_monotonic(&sorted[0], &mut cursor)
                .expect("empty"),
            None
        );
    }

    #[test]
    fn next_pack_offset_after_matches_linear_scan() {
        // Offsets deliberately not in OID order, as in real packs.
        let rows: Vec<(Vec<u8>, u64)> = (0..50u8)
            .map(|i| {
                let mut oid = vec![i; 20];
                oid[0] = i.wrapping_mul(37);
                (oid, 12 + (u64::from(i) * 7 % 50) * 30)
            })
            .collect();
        let idx = parse_pack_index_bytes(Path::new("order.idx"), build_v1_idx_bytes(&rows), false)
            .expect("parse v1 idx");
        let offsets: Vec<u64> = rows.iter().map(|r| r.1).collect();
        let pack_end = 12 + 50 * 30 - 10;
        for probe in (0..pack_end + 40).step_by(5) {
            let expected = offsets
                .iter()
                .copied()
                .filter(|&o| o > probe && o <= pack_end)
                .min()
                .unwrap_or(pack_end);
            assert_eq!(
                idx.next_pack_offset_after(probe, pack_end).expect("next"),
                expected,
                "probe {probe}"
            );
        }
        for (i, &off) in offsets.iter().enumerate() {
            let pos = idx.find_position_by_offset_sorted(off).expect("lookup");
            let pos = pos.expect("every row offset resolves");
            assert_eq!(idx.offset_at(pos).expect("offset"), off, "row {i}");
        }
        assert_eq!(idx.find_position_by_offset_sorted(13).expect("miss"), None);
    }

    #[test]
    fn detect_empty_v2_index_hash_width_from_file_size() {
        let fanout_end = 8 + 256 * 4;
        assert_eq!(
            detect_idx_hash_bytes_v2(1072, fanout_end, 0, Path::new("t.idx")).expect("sha1"),
            20
        );
        assert_eq!(
            detect_idx_hash_bytes_v2(1096, fanout_end, 0, Path::new("t.idx")).expect("sha256"),
            32
        );
        assert!(detect_idx_hash_bytes_v2(1073, fanout_end, 0, Path::new("t.idx")).is_err());
    }

    #[test]
    fn duplicate_oid_rows_parse_and_resolve_first_offset() {
        use crate::pack::write_v2_pack_index_from_trailer;
        use std::fs;

        let oid = ObjectId::from_bytes(&[0x05; 20]).unwrap();
        let dir = tempfile::tempdir().expect("tempdir");
        let idx_path = dir.path().join("dup-oid.idx");
        let pack_path = dir.path().join("dup-oid.pack");
        fs::write(&pack_path, b"PACK\x00\x00\x00\x02\x00\x00\x00\x00").expect("pack stub");
        write_v2_pack_index_from_trailer(
            &idx_path,
            &[(oid, 100, 0), (oid, 200, 0)],
            &[0u8; 20],
            20,
            None,
        )
        .expect("write dup rows");
        let mut idx =
            parse_pack_index_bytes(&idx_path, fs::read(&idx_path).unwrap(), false).expect("parse");
        idx.pack_path = pack_path;
        assert_eq!(idx.len(), 2);
        assert_eq!(idx.offset_at(0).expect("off0"), 100);
        assert_eq!(idx.offset_at(1).expect("off1"), 200);
        assert_eq!(idx.find_offset(&oid).expect("lookup"), Some(200));
    }

    #[test]
    fn verified_open_reports_idx_trailer_mismatch_as_typed_error() {
        use crate::pack::write_v2_pack_index_from_trailer;
        use std::fs;

        let oid = ObjectId::from_bytes(&[0x07; 20]).unwrap();
        let dir = tempfile::tempdir().expect("tempdir");
        let idx_path = dir.path().join("trailer.idx");
        write_v2_pack_index_from_trailer(&idx_path, &[(oid, 12, 0)], &[0u8; 20], 20, None)
            .expect("write idx");
        open_pack_index_file(&idx_path, true).expect("intact trailer verifies");

        let mut bytes = fs::read(&idx_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&idx_path, &bytes).unwrap();

        open_pack_index_file(&idx_path, false).expect("unverified open ignores the trailer");
        let err = open_pack_index_file(&idx_path, true).expect_err("bad trailer");
        let message = err.to_string();
        assert!(
            message.starts_with("corrupt object: index checksum mismatch for "),
            "{message}"
        );
        let Error::Object(ObjectError::PackIndexChecksumMismatch { path, mismatch }) = err else {
            panic!("expected PackIndexChecksumMismatch: {message}");
        };
        assert_eq!(path, idx_path);
        assert_eq!(mismatch.found, bytes[bytes.len() - 20..]);
        assert_ne!(mismatch.expected, mismatch.found);
    }

    #[test]
    fn find_position_rejects_mismatched_hash_width() {
        let body = build_v1_idx_bytes(&[(vec![0x01; 20], 12)]);
        let idx = parse_pack_index_bytes(Path::new("w.idx"), body, false).expect("idx");
        let wide = ObjectId::from_bytes(&[0x01; 32]).expect("wide");
        assert!(idx.find_position(&wide).is_none());
    }

    #[test]
    fn pack_index_entry_matches_sha1_oid_rejects_wide_rows() {
        let body = build_v1_idx_bytes(&[(vec![0x01; 20], 12)]);
        let idx = parse_pack_index_bytes(Path::new("w.idx"), body, false).expect("idx");
        let entry = idx.iter().next().expect("row");
        let sha1 = ObjectId::from_bytes(&[0x01; 20]).expect("sha1");
        assert!(pack_index_entry_matches_sha1_oid(&entry, &sha1));
        let wide = ObjectId::from_bytes(&[0x01; 32]).expect("wide");
        assert!(!pack_index_entry_matches_sha1_oid(&entry, &wide));
    }

    #[test]
    fn v2_parse_rejects_inconsistent_large_offset_slot() {
        let oid = ObjectId::from_bytes(&[0x01; 20]).unwrap();
        let pack_trailer = [0u8; 20];
        let mut body = Vec::new();
        body.extend_from_slice(b"\xfftOc");
        body.extend_from_slice(&2u32.to_be_bytes());
        let fanout = compute_fanout_from_oid_slices(&[oid.as_bytes()]);
        for f in fanout {
            body.extend_from_slice(&f.to_be_bytes());
        }
        body.extend_from_slice(oid.as_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&0x8000_0001u32.to_be_bytes());
        body.extend_from_slice(&1000u64.to_be_bytes());
        body.extend_from_slice(&pack_trailer);
        body.extend_from_slice(&pack_trailer);
        parse_pack_index_bytes(Path::new("bad-large.idx"), body.clone(), false)
            .expect("lazy open skips large-slot assignment scan");
        let err = parse_pack_index_bytes(Path::new("bad-large.idx"), body, true).unwrap_err();
        assert!(matches!(err, Error::Object(ObjectError::Corrupt { .. })));
    }

    #[test]
    fn v2_large_offset_table_direct_index_many_rows() {
        use crate::pack::write_v2_pack_index_from_trailer;

        const N: u32 = 20_000;
        let mut rows: Vec<(ObjectId, u64, u32)> = Vec::with_capacity(N as usize);
        for i in 0..N {
            let mut bytes = [0u8; 20];
            bytes[0] = 0x07;
            bytes[1..5].copy_from_slice(&i.to_be_bytes());
            let oid = ObjectId::from_bytes(&bytes).expect("oid");
            let offset = (1u64 << 31) + u64::from(i) * 64;
            rows.push((oid, offset, 0));
        }
        let last_offset = rows.last().expect("row").1;
        let tmp = tempfile::tempdir().expect("tempdir");
        let idx_path = tmp.path().join("many-large.idx");
        write_v2_pack_index_from_trailer(&idx_path, &rows, &[0u8; 20], 20, None).expect("write");
        let bytes = std::fs::read(&idx_path).expect("read");
        let lazy = parse_pack_index_bytes(&idx_path, bytes.clone(), false).expect("lazy");
        let last_row = (N - 1) as usize;
        assert_eq!(lazy.offset_at(last_row).expect("last"), last_offset);
        assert_eq!(lazy.offset_at(0).expect("first"), (1u64 << 31));

        let off32_reads_first = v2_lookup_off32_reads(&lazy, 0);
        let off32_reads_last = v2_lookup_off32_reads(&lazy, last_row);
        assert_eq!(
            off32_reads_last, off32_reads_first,
            "large-offset lookup must not scan the off32 table from row 0"
        );
        assert_eq!(off32_reads_first, 1, "one off32 read per offset_at lookup");

        let large_reads_first = v2_lookup_large_offset_reads(&lazy, 0);
        let large_reads_last = v2_lookup_large_offset_reads(&lazy, last_row);
        assert_eq!(large_reads_last, large_reads_first);
        assert_eq!(
            large_reads_first, 1,
            "one large-offset slot read per lookup"
        );

        let mut swapped = bytes;
        let off32_base = 8 + 256 * 4 + 20 * (N as usize) + 4 * (N as usize);
        let second_off32 = off32_base + 4;
        swapped[second_off32..second_off32 + 4].copy_from_slice(&0x8000_0000u32.to_be_bytes());
        let lazy_swap =
            parse_pack_index_bytes(&idx_path, swapped, false).expect("lazy swapped slot");
        assert_eq!(lazy_swap.offset_at(1).expect("swapped"), 1u64 << 31);
        let mut swapped_for_verify = std::fs::read(&idx_path).expect("read");
        swapped_for_verify[second_off32..second_off32 + 4]
            .copy_from_slice(&0x8000_0000u32.to_be_bytes());
        let err = parse_pack_index_bytes(&idx_path, swapped_for_verify, true).expect_err("verify");
        assert!(matches!(err, Error::Object(ObjectError::Corrupt { .. })));
    }

    #[test]
    fn find_position_large_fanout_bucket_sha256_v2_no_panic() {
        use crate::pack::write_v2_pack_index_from_trailer;
        let mut rows: Vec<(ObjectId, u64, u32)> = Vec::new();
        for i in 0..64u8 {
            let mut bytes = [0u8; 32];
            bytes[0] = 0x07;
            bytes[31] = i;
            let oid = ObjectId::from_bytes(&bytes).expect("oid");
            rows.push((oid, u64::from(i) * 8 + 512, 0));
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let idx_path = tmp.path().join("big-v2.idx");
        write_v2_pack_index_from_trailer(&idx_path, &rows, &[0u8; 32], 32, None).expect("write v2");
        let bytes = std::fs::read(&idx_path).expect("read idx");
        let idx = parse_pack_index_bytes(&idx_path, bytes, false).expect("parse v2 idx");
        assert_eq!(idx.len(), 64);
        assert_eq!(idx.hash_bytes(), 32);
        for (oid, _, _) in &rows {
            assert!(idx.find_position(oid).is_some(), "missing {}", oid.to_hex());
        }
    }
}
