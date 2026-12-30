//! Per-path `diff` attributes from the same stack as [`super::funcname_attrs::PatchFuncnameAttrs`].

use std::path::Path;
use std::sync::Arc;

use crate::attributes::{load_gitattributes_for_diff, AttrValue, DiffAttributes};
use crate::config::{parse_bool, ConfigSet};
use crate::crlf::DiffAttr;
use crate::error::Result;
use crate::merge_diff::{diff_driver_forces_text, diff_textconv_active};
use crate::objects::FileMode;
use crate::repo::Repository;

/// Work-tree attribute stack loaded once per diff (cheap to clone into worker threads).
#[derive(Clone)]
pub(crate) struct DiffPathAttrs {
    stack: Arc<DiffAttributes>,
}

impl DiffPathAttrs {
    /// Load attributes the same way as `git diff` (nested `.gitattributes`, `attr.tree`, …).
    ///
    /// # Errors
    ///
    /// Propagates attribute load failures.
    pub(crate) fn load(repo: &Repository) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            stack: Arc::new(load_gitattributes_for_diff(repo)?),
        }))
    }

    /// Resolved `diff` attribute for a repository-relative path.
    #[must_use]
    pub(crate) fn diff_attr(&self, path: &str) -> DiffAttr {
        let map = self.stack.collect_attrs_for_path(path, false);
        diff_attr_from_map(&map)
    }

    /// Whether `-diff` / `binary` forces a binary diff without inspecting content.
    #[must_use]
    pub(crate) fn diff_attr_forces_binary(&self, path: &str) -> bool {
        matches!(self.diff_attr(path), DiffAttr::Unset)
    }

    /// Whether bare `diff` forces a textual diff even when the blob contains NUL.
    #[must_use]
    pub(crate) fn diff_attr_forces_text(&self, path: &str) -> bool {
        matches!(self.diff_attr(path), DiffAttr::Set)
    }

    /// True when a path's attributes or textconv require reading content above
    /// [`crate::objects::odb::Odb::big_file_threshold`].
    ///
    /// # Errors
    ///
    /// Propagates config load failures when `git_dir` is needed for driver lookup.
    pub(crate) fn diff_side_must_read_large_blob(
        &self,
        git_dir: &Path,
        config: &ConfigSet,
        path: &str,
    ) -> Result<bool> {
        if self.diff_attr_forces_text(path) {
            return Ok(true);
        }
        if self.diff_attr_forces_binary(path) {
            return Ok(false);
        }
        if diff_textconv_active(git_dir, config, path) {
            return Ok(true);
        }
        Ok(diff_driver_forces_text(git_dir, config, path))
    }

    /// Classify one side's bytes as binary for diff output, honoring Git's `diff` attribute.
    #[must_use]
    pub(crate) fn side_content_is_binary(
        &self,
        git_dir: &Path,
        config: &ConfigSet,
        path: &str,
        data: &[u8],
        mode: FileMode,
    ) -> bool {
        classify_side_binary(self.diff_attr(path), git_dir, config, path, data, mode)
    }

    /// Whether a combined merge path should emit binary diff output (all parent sides + result).
    #[must_use]
    pub(crate) fn combined_path_is_binary(
        &self,
        git_dir: &Path,
        config: &ConfigSet,
        path: &str,
        blobs: &[&[u8]],
    ) -> bool {
        if self.diff_attr_forces_binary(path) {
            return true;
        }
        if self.diff_attr_forces_text(path) {
            return false;
        }
        blobs
            .iter()
            .any(|blob| self.side_content_is_binary(git_dir, config, path, blob, FileMode::REGULAR))
    }
}

/// Map collected attribute values to [`DiffAttr`].
#[must_use]
pub(crate) fn diff_attr_from_map(map: &std::collections::HashMap<String, AttrValue>) -> DiffAttr {
    match map.get("diff") {
        Some(AttrValue::Unset) => DiffAttr::Unset,
        Some(AttrValue::Set) => DiffAttr::Set,
        Some(AttrValue::Value(driver)) if !driver.is_empty() => DiffAttr::Driver(driver.clone()),
        _ => DiffAttr::Unspecified,
    }
}

/// Classify one side as binary given a resolved [`DiffAttr`].
#[must_use]
pub(crate) fn classify_side_binary(
    diff_attr: DiffAttr,
    _git_dir: &Path,
    config: &ConfigSet,
    _path: &str,
    data: &[u8],
    mode: FileMode,
) -> bool {
    match diff_attr {
        DiffAttr::Unset => true,
        DiffAttr::Set => false,
        DiffAttr::Driver(ref driver) => {
            if mode == FileMode::SYMLINK {
                return false;
            }
            if driver_textconv_active(config, driver) {
                return false;
            }
            if driver_binary_config(config, driver) == Some(true) {
                return true;
            }
            if driver_binary_config(config, driver) == Some(false) {
                return false;
            }
            crate::crlf::is_binary(data)
        }
        DiffAttr::Unspecified => crate::crlf::is_binary(data),
    }
}

fn driver_binary_config(config: &ConfigSet, driver: &str) -> Option<bool> {
    config
        .value(&format!("diff.{driver}.binary"))
        .and_then(|v| parse_bool(v.as_str()).ok())
}

fn driver_textconv_active(config: &ConfigSet, driver: &str) -> bool {
    config
        .value(&format!("diff.{driver}.textconv"))
        .is_some_and(|s| !s.trim().is_empty())
}
