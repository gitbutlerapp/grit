//! On-disk object source for one `objects/` directory (MIDX, packs, loose).

use crate::error::ObjectError;
use std::collections::HashSet;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::diagnostics::DiagnosticsHandle;
use crate::error::{Error, Result};
use crate::hash;
use crate::midx::midx_oid_listed_in_tip;
use crate::objects::{HashAlgo, Object, ObjectId, ObjectIdPrefix, ObjectInfo, ObjectKind};
use crate::pack::{self, PackLookupOptions};
use crate::pack_store::PackStore;

use super::{
    LocalSizedRead, LooseStore, MidxObjects, MidxObjectsStatus, ObjectStore, ObjectStream,
    PackedObjects, WritableObjectStore,
};
use crate::odb::{empty_tree_oid_matches, WriteOptions};

/// Read/write object storage backed by one `objects/` directory tree.
pub struct FilesSource {
    objects_dir: PathBuf,
    loose: LooseStore,
    packs: PackedObjects,
    midx: MidxObjects,
    use_midx: bool,
    midx_tip_listing_for_exists: bool,
    _diagnostics: DiagnosticsHandle,
}

impl std::fmt::Debug for FilesSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilesSource")
            .field("objects_dir", &self.objects_dir)
            .field("use_midx", &self.use_midx)
            .finish()
    }
}

/// MIDX-related switches when opening a [`FilesSource`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FilesSourceOpenOptions {
    /// Read packs through a multi-pack-index when present.
    pub use_midx: bool,
    /// Use tip pack listing for MIDX `contains` probes (Git-compatible).
    pub midx_tip_listing_for_exists: bool,
}

impl FilesSource {
    fn with_pack_access<R>(&self, f: impl FnOnce() -> R) -> R {
        if PackStore::read_context_matches_objects_dir(&self.objects_dir) {
            f()
        } else if PackStore::has_context() {
            pack::with_alternate_pack_store(self.packs.pack_store().clone(), f)
        } else {
            PackStore::with_context(self.packs.pack_store().clone(), f)
        }
    }

    fn skip_loose_probe_after_empty_warmup(&self, oid: &ObjectId) -> bool {
        pack::pack_cache::trusted_verified_empty_pack_listing(&self.objects_dir)
            && self.loose.cached_absent_loose_path(oid)
    }

    /// Open a files source for `pack_store`'s directory.
    ///
    /// `use_midx` enables multi-pack-index reads when a chain is present.
    /// `midx_tip_listing_for_exists` matches Git's MIDX membership probe for [`ObjectStore::contains`].
    ///
    /// # Errors
    ///
    /// Propagates [`MidxObjects::new`] failures other than a missing index.
    pub fn open(
        pack_store: Arc<PackStore>,
        loose: LooseStore,
        use_midx: bool,
        midx_tip_listing_for_exists: bool,
        diagnostics: DiagnosticsHandle,
    ) -> Result<Self> {
        Self::open_with_options(
            pack_store,
            loose,
            &FilesSourceOpenOptions {
                use_midx,
                midx_tip_listing_for_exists,
            },
            diagnostics,
        )
    }

    /// Like [`Self::open`], with switches grouped in [`FilesSourceOpenOptions`].
    pub fn open_with_options(
        pack_store: Arc<PackStore>,
        loose: LooseStore,
        options: &FilesSourceOpenOptions,
        diagnostics: DiagnosticsHandle,
    ) -> Result<Self> {
        let midx = MidxObjects::new(Arc::clone(&pack_store), options.use_midx)?;
        Ok(Self {
            objects_dir: pack_store.objects_dir().to_path_buf(),
            loose,
            packs: PackedObjects::new(pack_store),
            midx,
            use_midx: options.use_midx,
            midx_tip_listing_for_exists: options.midx_tip_listing_for_exists,
            _diagnostics: diagnostics,
        })
    }

    /// `objects/` root for this source.
    #[must_use]
    pub fn objects_dir(&self) -> &Path {
        &self.objects_dir
    }

    /// Loose-object backend (writes target this store).
    #[must_use]
    pub fn loose_store(&self) -> &LooseStore {
        &self.loose
    }

    /// Shared pack read backend.
    #[must_use]
    pub fn packed_objects(&self) -> &PackedObjects {
        &self.packs
    }

    /// Whether `oid` is materialized under this `objects/` tree (local loose or non-promisor pack).
    #[must_use]
    pub fn exists_local_materialized(&self, oid: &ObjectId) -> bool {
        super::local_object_materialized(&self.objects_dir, oid)
    }

    /// Resolve duplicate-write short-circuit for this directory before creating a loose file.
    ///
    /// Returns `Some(oid)` when the object is already present locally and was freshened when
    /// appropriate. When `options.trust_new_loose` is set, only an existing loose file stops the
    /// write (callers may still consult alternates).
    pub fn try_finish_duplicate_write(
        &self,
        oid: &ObjectId,
        options: WriteOptions,
    ) -> Result<Option<ObjectId>> {
        if let Some(existing) = self.loose.try_finish_if_loose_present(oid, options)? {
            return Ok(Some(existing));
        }
        if options.trust_new_loose {
            return Ok(None);
        }
        if options.assume_loose_only_existence && self.exists_local_materialized(oid) {
            if self.freshen(oid)? {
                return Ok(Some(*oid));
            }
            // Cruft packs (and other unfreshenable local copies) must not block loose
            // materialization — matches `try_freshen_existing_local` / unpack-objects.
            return Ok(None);
        }
        Ok(None)
    }

    /// Write zlib-compressed store bytes for a precomputed `oid` into this source's loose store.
    ///
    /// # Errors
    ///
    /// Same as [`WritableObjectStore::write`].
    pub fn write_zlib_prehashed(
        &self,
        oid: &ObjectId,
        zlib_store: &[u8],
        options: WriteOptions,
    ) -> Result<ObjectId> {
        if let Some(existing) = self.try_finish_duplicate_write(oid, options)? {
            return Ok(existing);
        }
        self.loose.write_zlib_prehashed(oid, zlib_store, options)
    }

    /// Whether a loose object file exists but could not be parsed (caller may consult alternates).
    pub fn local_loose_exists_but_unreadable(&self, oid: &ObjectId, err: &Error) -> bool {
        if !self.loose.object_path(oid).is_file() {
            return false;
        }
        matches!(
            err,
            Error::Object(ObjectError::Corrupt { .. })
                | Error::Object(ObjectError::CorruptLoose { .. })
                | Error::Object(ObjectError::LooseHashMismatch { .. })
                | Error::Object(ObjectError::Zlib { .. })
        )
    }

    fn midx_pack_filter_active(&self) -> bool {
        self.use_midx && self.midx.status() == MidxObjectsStatus::Active
    }

    /// Whether an on-disk multi-pack-index chain drives reads for this `objects/` tree.
    pub(crate) fn midx_reads_active(&self) -> bool {
        self.midx_pack_filter_active()
    }

    fn midx_read_should_fallback_to_packs(err: &Error) -> bool {
        err.is_damaged_object() || err.is_missing_pack_file()
    }

    fn try_read_object_into(
        &self,
        oid: &ObjectId,
        populate_delta_lru: bool,
        buf: &mut Vec<u8>,
    ) -> Result<Option<ObjectKind>> {
        if empty_tree_oid_matches(self.hash_algo(), oid) {
            buf.clear();
            return Ok(Some(ObjectKind::Tree));
        }

        let midx_pack_filter = self.midx_pack_filter_active();
        let pack_opts = PackLookupOptions {
            skip_midx_covered_packs: midx_pack_filter,
            only_midx_covered_packs: false,
        };

        if self.use_midx {
            match self.midx.read_into(oid, buf) {
                Ok(Some(kind)) => return Ok(Some(kind)),
                Ok(None) => {}
                Err(Error::Object(ObjectError::Midx(_))) => {}
                Err(err) if Self::midx_read_should_fallback_to_packs(&err) => {}
                Err(err) => return Err(err),
            }
        }

        match pack::try_read_object_from_packs_with_options_into(
            &self.objects_dir,
            oid,
            pack_opts,
            populate_delta_lru,
            buf,
        ) {
            Ok(kind) => return Ok(Some(kind)),
            Err(Error::Object(ObjectError::NotFound { .. })) => {}
            Err(err) => return Err(err),
        }

        if midx_pack_filter {
            match pack::try_read_object_from_packs_with_options_into(
                &self.objects_dir,
                oid,
                PackLookupOptions::MIDX_COVERED_PACKS,
                populate_delta_lru,
                buf,
            ) {
                Ok(kind) => return Ok(Some(kind)),
                Err(Error::Object(ObjectError::NotFound { .. })) => {}
                Err(err) => return Err(err),
            }
        }

        if self.skip_loose_probe_after_empty_warmup(oid) {
            return Ok(None);
        }
        #[cfg(test)]
        crate::hot_path_test_metrics::record_loose_path_open_for_active_scope();
        self.loose.read_into(oid, buf)
    }

    fn try_read_object(&self, oid: &ObjectId) -> Result<Option<Object>> {
        if empty_tree_oid_matches(self.hash_algo(), oid) {
            return Ok(Some(Object {
                kind: ObjectKind::Tree,
                data: Vec::new(),
            }));
        }

        let midx_pack_filter = self.midx_pack_filter_active();
        let pack_opts = PackLookupOptions {
            skip_midx_covered_packs: midx_pack_filter,
            only_midx_covered_packs: false,
        };

        if self.use_midx {
            match self.midx.read(oid) {
                Ok(Some(obj)) => return Ok(Some(obj)),
                Ok(None) => {}
                Err(Error::Object(ObjectError::Midx(_))) => {}
                Err(err) if Self::midx_read_should_fallback_to_packs(&err) => {}
                Err(err) => return Err(err),
            }
        }

        match pack::try_read_object_from_packs_with_options(&self.objects_dir, oid, pack_opts) {
            Ok(obj) => return Ok(Some(obj)),
            Err(Error::Object(ObjectError::NotFound { .. })) => {}
            Err(err) => return Err(err),
        }

        if midx_pack_filter {
            match pack::try_read_object_from_packs_with_options(
                &self.objects_dir,
                oid,
                PackLookupOptions::MIDX_COVERED_PACKS,
            ) {
                Ok(obj) => return Ok(Some(obj)),
                Err(Error::Object(ObjectError::NotFound { .. })) => {}
                Err(err) => return Err(err),
            }
        }

        if self.skip_loose_probe_after_empty_warmup(oid) {
            return Ok(None);
        }
        #[cfg(test)]
        crate::hot_path_test_metrics::record_loose_path_open_for_active_scope();
        self.loose.read(oid)
    }

    fn try_read_info(&self, oid: &ObjectId) -> Result<Option<ObjectInfo>> {
        if empty_tree_oid_matches(self.hash_algo(), oid) {
            return Ok(Some(ObjectInfo {
                kind: ObjectKind::Tree,
                size: 0,
            }));
        }

        let midx_pack_filter = self.midx_pack_filter_active();
        let pack_opts = PackLookupOptions {
            skip_midx_covered_packs: midx_pack_filter,
            only_midx_covered_packs: false,
        };

        if self.use_midx {
            match self.midx.read_info(oid) {
                Ok(Some(info)) => return Ok(Some(info)),
                Ok(None) => {}
                Err(Error::Object(ObjectError::Midx(_))) => {}
                Err(err) if Self::midx_read_should_fallback_to_packs(&err) => {}
                Err(err) => return Err(err),
            }
        }

        match pack::try_read_object_info_from_packs_with_options(&self.objects_dir, oid, pack_opts)
        {
            Ok(info) => return Ok(Some(info)),
            Err(Error::Object(ObjectError::NotFound { .. })) => {}
            Err(err) => return Err(err),
        }

        if midx_pack_filter {
            match pack::try_read_object_info_from_packs_with_options(
                &self.objects_dir,
                oid,
                PackLookupOptions::MIDX_COVERED_PACKS,
            ) {
                Ok(info) => return Ok(Some(info)),
                Err(Error::Object(ObjectError::NotFound { .. })) => {}
                Err(err) => return Err(err),
            }
        }

        if self.skip_loose_probe_after_empty_warmup(oid) {
            return Ok(None);
        }
        #[cfg(test)]
        crate::hot_path_test_metrics::record_loose_path_open_for_active_scope();
        self.loose.read_info(oid)
    }

    /// Find `oid` locally, reading it only when it is a loose object of at most `limit` bytes.
    ///
    /// Packed objects are not read here ([`LocalSizedRead::Packed`]); one stored whole is sized
    /// from its entry header without inflating it. Loose objects are opened once, and inflation
    /// stops at the header when the object is too large.
    ///
    /// # Errors
    ///
    /// Propagates pack lookup and loose read failures.
    pub(crate) fn read_unless_larger(&self, oid: &ObjectId, limit: u64) -> Result<LocalSizedRead> {
        let probe = || {
            match pack::locate_packed_whole_object(&self.objects_dir, oid, false)? {
                pack::PackedEntry::Whole(whole) => {
                    return Ok(LocalSizedRead::Packed(Some(whole.size)))
                }
                pack::PackedEntry::NotWhole => return Ok(LocalSizedRead::Packed(None)),
                pack::PackedEntry::Absent => {}
            }
            Ok(match self.loose.read_unless_larger(oid, limit)? {
                Some(read) => LocalSizedRead::Loose(read),
                None => LocalSizedRead::Missing,
            })
        };
        self.with_pack_access(probe)
    }

    fn read_with_pack_retry(&self, oid: &ObjectId) -> Result<Option<Object>> {
        match self.try_read_object(oid) {
            Ok(Some(obj)) => Ok(Some(obj)),
            Ok(None) => {
                if pack::reprepare_pack_directory_on_miss(&self.objects_dir)? {
                    self.try_read_object(oid)
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn read_with_pack_retry_into(
        &self,
        oid: &ObjectId,
        populate_delta_lru: bool,
        buf: &mut Vec<u8>,
    ) -> Result<Option<ObjectKind>> {
        match self.try_read_object_into(oid, populate_delta_lru, buf) {
            Ok(Some(kind)) => Ok(Some(kind)),
            Ok(None) => {
                if pack::reprepare_pack_directory_on_miss(&self.objects_dir)? {
                    self.try_read_object_into(oid, populate_delta_lru, buf)
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn read_info_with_pack_retry(&self, oid: &ObjectId) -> Result<Option<ObjectInfo>> {
        match self.try_read_info(oid) {
            Ok(Some(info)) => Ok(Some(info)),
            Ok(None) => {
                if pack::reprepare_pack_directory_on_miss(&self.objects_dir)? {
                    self.try_read_info(oid)
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn contains_in_packs(&self, oid: &ObjectId) -> Result<bool> {
        let indexes = pack::read_local_pack_indexes_cached(&self.objects_dir)?;
        if indexes.is_empty() && !pack_directory_has_index_files(&self.objects_dir) {
            if self.midx_tip_listing_for_exists && self.use_midx {
                match midx_oid_listed_in_tip(&self.objects_dir, oid) {
                    Ok(Some(true)) => return Ok(true),
                    Ok(Some(false)) | Ok(None) => {}
                    Err(_) => return Ok(false),
                }
            }
            return Ok(false);
        }
        let filter = super::PackFilter {
            include_promisor: true,
            include_cruft: true,
        };
        if self.packs.contains_filtered(oid, filter)? {
            return Ok(true);
        }
        if pack::reprepare_pack_directory_on_miss(&self.objects_dir)?
            && self.packs.contains_filtered(oid, filter)?
        {
            return Ok(true);
        }
        if self.midx_tip_listing_for_exists && self.use_midx {
            match midx_oid_listed_in_tip(&self.objects_dir, oid) {
                Ok(Some(true)) => return Ok(true),
                Ok(Some(false)) | Ok(None) => {}
                Err(_) => return Ok(false),
            }
        }
        Ok(false)
    }
}

impl FilesSource {
    /// [`ObjectStore::read_into`], keeping delta bases resolved from packs in the delta-base
    /// cache when `populate_delta_lru` is set.
    pub(crate) fn read_into_with_delta_policy(
        &self,
        oid: &ObjectId,
        populate_delta_lru: bool,
        buf: &mut Vec<u8>,
    ) -> Result<Option<ObjectKind>> {
        self.with_pack_access(|| self.read_with_pack_retry_into(oid, populate_delta_lru, buf))
    }

    /// See [`crate::odb::Odb::read_packed_commit_header_block_into`].
    pub(crate) fn read_packed_commit_header_block_into(
        &self,
        oid: &ObjectId,
        buf: &mut Vec<u8>,
    ) -> Result<bool> {
        self.with_pack_access(|| {
            pack::read_packed_commit_header_block_into(&self.objects_dir, oid, buf)
        })
    }

    /// See [`crate::odb::Odb::read_packed_commit_header_blocks`].
    pub(crate) fn read_packed_commit_header_blocks(
        &self,
        oids: &[ObjectId],
        found: impl FnMut(usize, &[u8]),
    ) -> Result<()> {
        self.with_pack_access(|| {
            pack::read_packed_commit_header_blocks(&self.objects_dir, oids, found)
        })
    }
}

impl ObjectStore for FilesSource {
    fn hash_algo(&self) -> HashAlgo {
        ObjectStore::hash_algo(&self.loose)
    }

    fn read(&self, oid: &ObjectId) -> Result<Option<Object>> {
        self.with_pack_access(|| self.read_with_pack_retry(oid))
    }

    fn read_into(&self, oid: &ObjectId, buf: &mut Vec<u8>) -> Result<Option<ObjectKind>> {
        self.read_into_with_delta_policy(oid, false, buf)
    }

    fn read_info(&self, oid: &ObjectId) -> Result<Option<ObjectInfo>> {
        self.with_pack_access(|| self.read_info_with_pack_retry(oid))
    }

    fn contains(&self, oid: &ObjectId) -> Result<bool> {
        if empty_tree_oid_matches(self.hash_algo(), oid) {
            return Ok(true);
        }
        if self.loose.object_path(oid).is_file() {
            return Ok(true);
        }
        self.with_pack_access(|| self.contains_in_packs(oid))
    }

    fn contains_many(&self, oids: &[ObjectId]) -> Result<Vec<bool>> {
        // Batches are mostly packed objects (cached trees, unchanged tree members), so
        // the loaded pack indexes answer first and only misses pay a loose-path stat.
        let filter = super::PackFilter {
            include_promisor: true,
            include_cruft: true,
        };
        let probe = || -> Result<Vec<bool>> {
            let all_indexes = pack::read_local_pack_indexes_cached(&self.objects_dir)?;
            let pack_dir_empty =
                all_indexes.is_empty() && !pack_directory_has_index_files(&self.objects_dir);

            let mut live = self.packs.live_filtered_pack_indexes(filter)?;
            let mut out = vec![false; oids.len()];
            let mut pending = Vec::new();

            for (i, oid) in oids.iter().enumerate() {
                if empty_tree_oid_matches(self.hash_algo(), oid) {
                    out[i] = true;
                    continue;
                }
                if self.loose.object_path(oid).is_file() {
                    out[i] = true;
                    continue;
                }
                if pack_dir_empty {
                    pending.push(i);
                    continue;
                }
                if self.packs.oid_in_live_indexes(&live, oid)? {
                    out[i] = true;
                } else {
                    pending.push(i);
                }
            }

            if !pending.is_empty()
                && !pack_dir_empty
                && pack::reprepare_pack_directory_on_miss(&self.objects_dir)?
            {
                live = self.packs.live_filtered_pack_indexes(filter)?;
                let mut still = Vec::new();
                for &i in &pending {
                    if self.packs.oid_in_live_indexes(&live, &oids[i])? {
                        out[i] = true;
                    } else {
                        still.push(i);
                    }
                }
                pending = still;
            }

            if self.midx_tip_listing_for_exists && self.use_midx {
                for &i in &pending {
                    match midx_oid_listed_in_tip(&self.objects_dir, &oids[i]) {
                        Ok(Some(true)) => out[i] = true,
                        Ok(Some(false)) | Ok(None) => {}
                        Err(_) => {}
                    }
                }
            }

            Ok(out)
        };
        self.with_pack_access(probe)
    }

    fn open_stream(&self, oid: &ObjectId) -> Result<Option<ObjectStream<'_>>> {
        if empty_tree_oid_matches(self.hash_algo(), oid) {
            return Ok(Some(ObjectStream {
                kind: ObjectKind::Tree,
                size: 0,
                reader: Box::new(std::io::Cursor::new(Vec::<u8>::new())),
            }));
        }
        self.with_pack_access(|| {
            if self.use_midx {
                match self.midx.open_stream(oid) {
                    Ok(Some(stream)) => return Ok(Some(stream)),
                    Ok(None) => {}
                    Err(Error::Object(ObjectError::Midx(_))) => {}
                    Err(err) if Self::midx_read_should_fallback_to_packs(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            match self.packs.open_stream(oid) {
                Ok(Some(stream)) => return Ok(Some(stream)),
                Ok(None) | Err(Error::Object(ObjectError::NotFound { .. })) => {}
                Err(err) => return Err(err),
            }
            self.loose.open_stream(oid)
        })
    }

    fn for_each_object(&self, f: &mut dyn FnMut(&ObjectId) -> ControlFlow<()>) -> Result<()> {
        let mut seen = HashSet::new();
        self.with_pack_access(|| {
            let mut layer = |store: &dyn ObjectStore| -> Result<bool> {
                super::for_each_propagate_break(store, &mut |oid| {
                    if !seen.insert(*oid) {
                        return ControlFlow::Continue(());
                    }
                    f(oid)
                })
            };
            if self.use_midx && layer(&self.midx)? {
                return Ok(());
            }
            if layer(&self.packs)? {
                return Ok(());
            }
            let _ = layer(&self.loose)?;
            Ok(())
        })
    }

    fn lookup_prefix(&self, prefix: &str, limit: usize, out: &mut Vec<ObjectId>) -> Result<()> {
        ObjectIdPrefix::from_hex(prefix, self.hash_algo())?;
        let mut seen: HashSet<ObjectId> = out.iter().copied().collect();
        self.with_pack_access(|| files_lookup_prefix_layers(self, prefix, limit, out, &mut seen))
    }

    fn refresh(&self) -> Result<bool> {
        self.with_pack_access(|| {
            let mut changed = self.packs.refresh()?;
            if self.midx.refresh()? {
                changed = true;
            }
            Ok(changed)
        })
    }
}

impl WritableObjectStore for FilesSource {
    fn write(&self, kind: ObjectKind, data: &[u8], options: WriteOptions) -> Result<ObjectId> {
        let oid = hash::hash_object(self.hash_algo(), kind, data)?;
        if let Some(existing) = self.try_finish_duplicate_write(&oid, options)? {
            return Ok(existing);
        }
        self.loose.write(kind, data, options)
    }

    fn freshen(&self, oid: &ObjectId) -> Result<bool> {
        if self.loose.freshen(oid)? {
            return Ok(true);
        }
        self.with_pack_access(|| self.packs.freshen_pack_containing(oid))
    }
}

fn pack_directory_has_index_files(objects_dir: &Path) -> bool {
    let pack_dir = objects_dir.join("pack");
    let Ok(entries) = std::fs::read_dir(pack_dir) else {
        return false;
    };
    entries
        .filter_map(|e| e.ok())
        .any(|ent| ent.path().extension().is_some_and(|ext| ext == "idx"))
}

fn files_lookup_prefix_layers(
    src: &FilesSource,
    prefix: &str,
    limit: usize,
    out: &mut Vec<ObjectId>,
    seen: &mut HashSet<ObjectId>,
) -> Result<()> {
    if src.use_midx {
        merge_prefix_matches(&src.midx, prefix, limit, out, seen)?;
        if limit != 0 && out.len() >= limit {
            return Ok(());
        }
    }
    merge_prefix_matches(&src.packs, prefix, limit, out, seen)?;
    if limit != 0 && out.len() >= limit {
        return Ok(());
    }
    merge_prefix_matches(&src.loose, prefix, limit, out, seen)
}

fn merge_prefix_matches(
    store: &dyn ObjectStore,
    prefix: &str,
    limit: usize,
    out: &mut Vec<ObjectId>,
    seen: &mut HashSet<ObjectId>,
) -> Result<()> {
    if limit != 0 && out.len() >= limit {
        return Ok(());
    }
    if limit == 0 {
        let mut scratch = Vec::new();
        store.lookup_prefix(prefix, 0, &mut scratch)?;
        for oid in scratch {
            if seen.insert(oid) {
                out.push(oid);
            }
        }
        return Ok(());
    }

    let goal = limit;
    let mut fetch = goal.saturating_sub(out.len());
    loop {
        let mut scratch = Vec::new();
        store.lookup_prefix(prefix, fetch, &mut scratch)?;
        let scratch_len = scratch.len();
        let before = out.len();
        for oid in scratch {
            if seen.insert(oid) {
                out.push(oid);
                if out.len() >= goal {
                    return Ok(());
                }
            }
        }
        if out.len() >= goal {
            return Ok(());
        }
        if scratch_len < fetch {
            return Ok(());
        }
        let need = goal.saturating_sub(out.len());
        if need == 0 {
            return Ok(());
        }
        fetch = if before == out.len() {
            fetch.saturating_add(need)
        } else {
            scratch_len.saturating_add(need)
        };
    }
}
