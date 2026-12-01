//! Remote configuration and transport operations scoped to a [`Repository`](crate::repo::Repository).

use crate::error::RefError;
use crate::worktree::WorktreeError;
use std::collections::{BTreeSet, HashSet};

use crate::config::{ConfigFile, ConfigScope, ConfigSet};
use crate::error::Error;
use crate::error::Result;
use crate::fetch_request::FetchRefspecError;
use crate::progress::CancelToken;
use crate::progress::ProgressSink;
use crate::refs::store::{Expected, RefName, RefNameRef, RefUpdate, RefUpdateFlags};
use crate::refs::{commit_ref_updates_on_store, list_refs_for_repository};
use crate::refspec::{fetch_specs_bind_local_ref, parse_fetch_refspec, RefspecItem};
use crate::remote::{
    inspect_remote, HttpClientFactory, InspectOptions, ListRefsOptions, Remote, RemoteError,
    RemoteRef, RemoteSummary, DEFAULT_REMOTE,
};
use crate::repo::Repository;
use crate::transfer::tracking_refs_gone_in;
use crate::transfer::{
    FetchAllOptions, FetchOptions, FetchOutcome, PushOptions, PushOutcome, PushRefSpec,
    TransferEndpoint,
};
use crate::url_rewrite;

/// Remote names and network operations for one open repository.
#[derive(Debug, Copy, Clone)]
pub struct RepositoryRemotes<'repo> {
    repo: &'repo Repository,
}

impl<'repo> RepositoryRemotes<'repo> {
    pub(crate) fn new(repo: &'repo Repository) -> Self {
        Self { repo }
    }

    /// Borrow the underlying repository.
    #[must_use]
    pub fn repository(&self) -> &'repo Repository {
        self.repo
    }

    /// Names of remotes with a configured `remote.<name>.url` in the merged config cascade.
    ///
    /// # Errors
    ///
    /// Propagates [`Repository::config`] failures.
    ///
    /// # Examples
    ///
    /// ```
    /// # use grit_lib::repo::Repository;
    /// # use std::path::Path;
    /// # fn demo() -> grit_lib::error::Result<()> {
    /// let repo = Repository::discover(Some(Path::new(".")), &grit_lib::config::environment::RepositoryOptions::empty())?;
    /// let names = repo.remotes().list()?;
    /// let _ = names;
    /// # Ok(())
    /// # }
    /// ```
    pub fn list(&self) -> Result<Vec<String>> {
        let config = self.repo.config().snapshot()?;
        Ok(configured_remote_names(config.as_ref()))
    }

    /// Every remote with a `remote.<name>.*` section, sorted by name, with its URL.
    ///
    /// Unlike [`Self::list`], this includes remotes that have config but no
    /// `remote.<name>.url` (their [`ConfiguredRemote::url`] is `None`).
    ///
    /// # Errors
    ///
    /// Propagates [`Repository::config`] failures.
    pub fn configured(&self) -> Result<Vec<ConfiguredRemote>> {
        let config = self.repo.config().snapshot()?;
        Ok(configured_remotes(config.as_ref()))
    }

    /// Replace the fetch or push URL for an existing remote.
    ///
    /// Fetch updates `remote.<name>.url`. Push removes every `remote.<name>.pushurl` entry and
    /// writes a single new one, matching `git remote set-url --push`. Writes the shared
    /// repository config (same rules as [`Self::add`]), then reloads config unless `dry_run`.
    ///
    /// # Errors
    ///
    /// - [`RemoteError::UnknownRemote`] when no `remote.<name>.*` section exists.
    /// - [`RemoteError::from`] when config cannot be read or written.
    pub fn set_url(
        &self,
        name: &str,
        url: &str,
        kind: RemoteUrlKind,
        dry_run: bool,
    ) -> crate::error::Result<UrlChange> {
        let config = self.repo.config().snapshot()?;
        if !has_remote_section(config.as_ref(), name) {
            return Err(RemoteError::UnknownRemote {
                name: name.to_owned(),
            }
            .into());
        }
        let old = match kind {
            RemoteUrlKind::Fetch => config.value(&format!("remote.{name}.url")),
            RemoteUrlKind::Push => config
                .value(&format!("remote.{name}.pushurl"))
                .filter(|u| !u.trim().is_empty()),
        };
        let change = UrlChange {
            old,
            new: url.to_owned(),
        };
        if dry_run {
            return Ok(change);
        }
        let path = crate::repo::common_git_dir_for_config(self.repo.git_dir()).join("config");
        let mut file = match ConfigFile::from_path(&path, ConfigScope::Local)? {
            Some(file) => file,
            None => ConfigFile::parse(&path, "", ConfigScope::Local)?,
        };
        match kind {
            RemoteUrlKind::Fetch => {
                let key = format!("remote.{name}.url");
                if file.count(&key)? > 1 {
                    file.unset(&key)?;
                }
                file.set(&key, url)?;
            }
            RemoteUrlKind::Push => {
                file.unset(&format!("remote.{name}.pushurl"))?;
                file.set(&format!("remote.{name}.pushurl"), url)?;
            }
        }
        file.write()?;
        self.repo.reload_config()?;
        Ok(change)
    }

    /// Add remote `name` at `url` to the repository's local config.
    ///
    /// Writes `remote.<name>.url` and the default fetch refspec
    /// `+refs/heads/*:refs/remotes/<name>/*` to the shared repository config (the common
    /// directory's `config`, also from a linked worktree that has its own admin `config`),
    /// then reloads [`Repository::config`]. The URL is stored as given and
    /// not validated, like Git.
    ///
    /// # Errors
    ///
    /// - [`RemoteError::InvalidRemoteName`] when `refs/remotes/<name>/…` would not be a valid ref.
    /// - [`RemoteError::RemoteExists`] when any `remote.<name>.*` key is already configured.
    /// - [`RemoteError::from`] when the config cannot be read, parsed, or written.
    pub fn add(&self, name: &str, url: &str) -> crate::error::Result<()> {
        if !crate::remote::is_valid_remote_name(name) {
            return Err(RemoteError::InvalidRemoteName {
                name: name.to_owned(),
            }
            .into());
        }
        if has_remote_section(self.repo.config().snapshot()?.as_ref(), name) {
            return Err(RemoteError::RemoteExists {
                name: name.to_owned(),
            }
            .into());
        }
        // Git keeps remotes in the common config even when a worktree admin dir has its own.
        let path = crate::repo::common_git_dir_for_config(self.repo.git_dir()).join("config");
        let mut file = match ConfigFile::from_path(&path, ConfigScope::Local)? {
            Some(file) => file,
            None => ConfigFile::parse(&path, "", ConfigScope::Local)?,
        };
        file.set(&format!("remote.{name}.url"), url)?;
        file.set(
            &format!("remote.{name}.fetch"),
            &format!("+refs/heads/*:refs/remotes/{name}/*"),
        )?;
        file.write()?;
        self.repo.reload_config()?;
        Ok(())
    }

    /// Add [`DEFAULT_REMOTE`] (`origin`) for `url` when the repository has no remotes at all,
    /// as after a first push to a URL from a fresh repository.
    ///
    /// Returns whether `origin` was added. Any `remote.<name>.*` section, with or without a URL,
    /// counts as a remote and leaves the config untouched.
    ///
    /// # Errors
    ///
    /// Same as [`Self::add`].
    pub fn add_origin_if_none(&self, url: &str) -> crate::error::Result<bool> {
        if !configured_remotes(self.repo.config().snapshot()?.as_ref()).is_empty() {
            return Ok(false);
        }
        self.add(DEFAULT_REMOTE, url)?;
        Ok(true)
    }

    /// Load `remote.<name>` URL(s) and fetch refspecs from config.
    ///
    /// # Errors
    ///
    /// Returns [`RemoteError::NoUrl`] when the remote is missing or has no URL.
    ///
    /// # Examples
    ///
    /// ```
    /// # use grit_lib::repo::Repository;
    /// # use std::path::Path;
    /// # fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// let repo = Repository::discover(Some(Path::new(".")), &grit_lib::config::environment::RepositoryOptions::empty())?;
    /// if let Ok(origin) = repo.remotes().get("origin") {
    ///     let _url = origin.fetch_url();
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn get(&self, name: &str) -> crate::error::Result<Remote> {
        let config = self.repo.config().snapshot()?;
        Remote::from_config(config.as_ref(), name)
    }

    /// Resolve a remote by name, falling back to [`DEFAULT_REMOTE`] when `name` is empty.
    ///
    /// # Errors
    ///
    /// Same as [`Self::get`].
    pub fn get_or_default(&self, name: &str) -> crate::error::Result<Remote> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            self.get(DEFAULT_REMOTE)
        } else {
            self.get(trimmed)
        }
    }

    /// List references on `remote` ([`Remote::list_refs`] with this repository as context).
    ///
    /// # Errors
    ///
    /// Propagates [`RemoteError`] from the wire or local transport.
    ///
    /// # Examples
    ///
    /// ```
    /// # use grit_lib::remote::{ListRefsOptions, Remote};
    /// # use grit_lib::repo::Repository;
    /// # use std::path::Path;
    /// # fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// let repo = Repository::discover(Some(Path::new(".")), &grit_lib::config::environment::RepositoryOptions::empty())?;
    /// let remote = Remote::from_url("/path/to/other.git")?;
    /// let refs = repo.remotes().ls_remote(&remote, &ListRefsOptions::default(), None)?;
    /// let _ = refs.len();
    /// # Ok(())
    /// # }
    /// ```
    pub fn ls_remote(
        &self,
        remote: &Remote,
        options: &ListRefsOptions,
        http_factory: Option<&dyn HttpClientFactory>,
    ) -> crate::error::Result<Vec<RemoteRef>> {
        remote.list_refs(Some(self.repo), options, http_factory)
    }

    /// Fetch from `remote` into this repository.
    ///
    /// # Errors
    ///
    /// Propagates transport and ref-update failures as [`RemoteError`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use grit_lib::progress::CancelToken;
    /// # use grit_lib::progress::NullProgress;
    /// # use grit_lib::remote::Remote;
    /// # use grit_lib::repo::Repository;
    /// # use grit_lib::remote::transfer::FetchOptions;
    /// # use std::path::Path;
    /// # fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// let repo = Repository::discover(Some(Path::new(".")), &grit_lib::config::environment::RepositoryOptions::empty())?;
    /// let remote = Remote::from_url("/path/to/upstream.git")?;
    /// let mut progress = NullProgress;
    /// let _out = repo
    ///     .remotes()
    ///     .fetch(&remote, FetchOptions::default(), &mut progress, &CancelToken::never(), None)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn fetch(
        &self,
        remote: &Remote,
        options: FetchOptions,
        progress: &mut dyn ProgressSink,
        cancel: &crate::progress::CancelToken,
        http_factory: Option<&dyn HttpClientFactory>,
    ) -> crate::error::Result<FetchOutcome> {
        remote.fetch(self.repo, options, progress, cancel, http_factory)
    }

    /// Fetch into this repository from an `endpoint` whose transport the caller supplies: a
    /// repository path on this machine, an open [`Connection`](crate::transport::Connection),
    /// or a smart-HTTP URL with an [`HttpClient`](crate::transport::http::HttpClient).
    ///
    /// Refspec matching, tag following, prune, shallow and filter options, and the outcome are
    /// the same as [`Self::fetch`]. Objects land in this repository's object store. A local
    /// endpoint copies or links the objects the wire protocol would send; a connection or
    /// HTTP endpoint negotiates protocol v0, v1 or v2 as advertised. The engine may update
    /// `options` while it runs (for example the filter chosen from accepted promisor remotes).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] when `cancel` fires, and propagates transport, negotiation,
    /// pack ingest, refspec and ref-update failures.
    ///
    /// # Examples
    ///
    /// ```
    /// # use grit_lib::progress::CancelToken;
    /// # use grit_lib::progress::NullProgress;
    /// # use grit_lib::remote::transfer::{FetchOptions, TransferEndpoint};
    /// # use grit_lib::repo::{InitOptions, Repository};
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let (upstream, _) = Repository::init(&dir.path().join("upstream"), &InitOptions::default())?;
    /// let (repo, _) = Repository::init(&dir.path().join("clone"), &InitOptions::default())?;
    /// let mut options = FetchOptions::default();
    /// options.refspecs = vec!["+refs/heads/*:refs/remotes/origin/*".to_owned()];
    /// let outcome = repo.remotes().fetch_from(
    ///     TransferEndpoint::Local(upstream.git_dir()),
    ///     &mut options,
    ///     &mut NullProgress,
    ///     &CancelToken::never(),
    /// )?;
    /// assert_eq!(outcome.transfer.objects, 0);
    /// # Ok(())
    /// # }
    /// ```
    pub fn fetch_from(
        &self,
        endpoint: TransferEndpoint<'_>,
        options: &mut FetchOptions,
        progress: &mut dyn ProgressSink,
        cancel: &CancelToken,
    ) -> Result<FetchOutcome> {
        match endpoint {
            TransferEndpoint::Local(remote_git_dir) => crate::transfer::fetch_local_into(
                self.repo,
                remote_git_dir,
                options,
                progress,
                cancel,
            ),
            TransferEndpoint::Connection(conn) => {
                crate::fetch::fetch_remote_into(self.repo, conn, options, progress, cancel)
            }
            TransferEndpoint::Http { client, url } => crate::transport::http::http_fetch(
                client, self.repo, url, options, progress, cancel,
            ),
        }
    }

    /// Push `refs` from this repository to an `endpoint` whose transport the caller supplies.
    ///
    /// The ref-update decisions, pack, and [`PushOutcome`] are the same as [`Self::push`], but
    /// the client-side `pre-push` hook does not run. A local endpoint applies the remote
    /// repository's receive policy and runs its receive hooks, as `git receive-pack` would;
    /// connection and HTTP endpoints need a protocol v0/v1 receive-pack.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] when `cancel` fires, an error when a source object is
    /// missing or the pack build fails, and transport and report-parsing failures.
    /// An atomic push to a server without `atomic` support returns
    /// [`RemoteError::PushAtomicUnsupported`] before anything is sent.
    pub fn push_to(
        &self,
        endpoint: TransferEndpoint<'_>,
        refs: &[PushRefSpec],
        options: &PushOptions,
        progress: &mut dyn ProgressSink,
        cancel: &CancelToken,
    ) -> Result<PushOutcome> {
        match endpoint {
            TransferEndpoint::Local(remote_git_dir) => crate::transfer::push_local_from(
                self.repo,
                remote_git_dir,
                refs,
                options,
                progress,
                cancel,
                None,
            ),
            TransferEndpoint::Connection(conn) => crate::push::push_remote_from(
                self.repo, conn, refs, options, progress, cancel, None,
            ),
            TransferEndpoint::Http { client, url } => {
                crate::push::push_http(client, self.repo, url, refs, options, progress, cancel)
            }
        }
    }

    /// Fetch from every configured remote in config load order, skipping
    /// `remote.<name>.skipFetchAll=true` entries.
    ///
    /// Each remote's refspecs, tag mode and prune come from its config, resolved with
    /// [`resolve_fetch_prune`](crate::remote::transfer::resolve_fetch_prune) and
    /// [`resolve_fetch_tags`](crate::remote::transfer::resolve_fetch_tags) against the
    /// overrides in `options` ([`FetchAllOptions::prune`], [`FetchAllOptions::tags`]).
    /// Failures are recorded per remote and fetching continues.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::Error::Config`] when the config cannot be read or prune config
    /// is invalid for a remote, and [`Error::Cancelled`] when `cancel` fires.
    pub fn fetch_all(
        &self,
        options: &FetchAllOptions,
        progress: &mut dyn ProgressSink,
        cancel: &CancelToken,
        http_factory: Option<&dyn HttpClientFactory>,
    ) -> Result<Vec<(String, crate::error::Result<FetchOutcome>)>> {
        use crate::remote::transfer::{resolve_fetch_prune, resolve_fetch_tags};

        let config = self.repo.config().snapshot()?;
        let config = config.as_ref();
        let base = &options.fetch;
        let mut results = Vec::new();
        for name in configured_remote_names_in_config_order(config) {
            crate::progress::poll_cancel(progress, cancel)?;
            if remote_skip_fetch_all(config, &name) {
                continue;
            }
            let prune = resolve_fetch_prune(config, &name, options.prune)?;
            let tags = resolve_fetch_tags(config, &name, options.tags);
            let mut opts = FetchOptions::new();
            opts.tags = tags;
            opts.prune = prune;
            opts.dry_run = base.dry_run;
            opts.fetch_depth = base.fetch_depth;
            opts.deepen_since = base.deepen_since.clone();
            opts.deepen_not = base.deepen_not.clone();
            opts.index_pack_threads = base.index_pack_threads;
            opts.thread_policy = self.repo.thread_policy();
            opts.environment = base.environment.clone();
            opts.pack_spool_only = base.pack_spool_only;
            opts.http_protocol_version = base.http_protocol_version;
            opts.remote_progress = base.remote_progress;
            let outcome = self
                .get(&name)
                .and_then(|remote| self.fetch(&remote, opts, progress, cancel, http_factory));
            if matches!(&outcome, Err(crate::error::Error::Cancelled)) {
                return Err(crate::error::Error::Cancelled);
            }
            results.push((name, outcome));
            crate::progress::poll_cancel(progress, cancel)?;
        }
        Ok(results)
    }

    /// Push `refs` to `remote` from this repository.
    ///
    /// # Errors
    ///
    /// Propagates transport and ref-update failures as [`RemoteError`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use grit_lib::progress::CancelToken;
    /// # use grit_lib::progress::NullProgress;
    /// # use grit_lib::remote::Remote;
    /// # use grit_lib::repo::Repository;
    /// # use grit_lib::remote::transfer::{PushOptions, PushRefSpec};
    /// # use std::path::Path;
    /// # fn demo() -> Result<(), Box<dyn std::error::Error>> {
    /// let repo = Repository::discover(Some(Path::new(".")), &grit_lib::config::environment::RepositoryOptions::empty())?;
    /// let remote = Remote::from_url("/path/to/upstream.git")?;
    /// let mut progress = NullProgress;
    /// let refs: Vec<PushRefSpec> = Vec::new();
    /// let _out = repo
    ///     .remotes()
    ///     .push(&remote, &refs, PushOptions::default(), &mut progress, &CancelToken::never(), None)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn push(
        &self,
        remote: &Remote,
        refs: &[PushRefSpec],
        options: PushOptions,
        progress: &mut dyn ProgressSink,
        cancel: &crate::progress::CancelToken,
        http_factory: Option<&dyn HttpClientFactory>,
    ) -> crate::error::Result<PushOutcome> {
        remote.push(self.repo, refs, options, progress, cancel, http_factory)
    }

    /// Summarize a configured remote: URLs, default branch, tracking branch states, pull config.
    ///
    /// With [`InspectOptions::query`], contacts the remote (like `git remote show`) to classify
    /// branches as tracked, new, or stale. Without a query, branch states come from local
    /// remote-tracking refs only (every branch is reported as tracked).
    ///
    /// # Errors
    ///
    /// - [`RemoteError::UnknownRemote`] when `name` is not configured.
    /// - [`RemoteError::NoUrl`] when the remote has no URL.
    /// - Propagates transport and ref errors as [`RemoteError::from`].
    pub fn inspect(
        &self,
        name: &str,
        options: &InspectOptions,
        http_factory: Option<&dyn HttpClientFactory>,
    ) -> crate::error::Result<RemoteSummary> {
        inspect_remote(self.repo, name, options, http_factory)
    }

    /// Delete stale remote-tracking refs for `name` without fetching.
    ///
    /// Contacts the remote (same transports as [`Self::fetch`]), compares advertised refs to
    /// local tracking refs using the same rules as `git fetch --prune`, and deletes refs whose
    /// upstream branch is gone. `refs/remotes/<name>/HEAD` is never removed.
    ///
    /// Returns the full ref names deleted, or that would be deleted when `dry_run` is true.
    ///
    /// # Errors
    ///
    /// - [`RemoteError::UnknownRemote`] when `name` is not configured.
    /// - Propagates transport and ref-update failures as [`RemoteError::from`].
    pub fn prune(
        &self,
        name: &str,
        dry_run: bool,
        http_factory: Option<&dyn HttpClientFactory>,
    ) -> crate::error::Result<Vec<String>> {
        let config = self.repo.config().snapshot()?;
        if !has_remote_section(config.as_ref(), name) {
            return Err(RemoteError::UnknownRemote {
                name: name.to_owned(),
            }
            .into());
        }
        let specs = load_remote_fetch_specs(config.as_ref(), name)?;
        let positive: Vec<RefspecItem> = specs.iter().filter(|s| !s.negative).cloned().collect();
        let remote = Remote::from_config(config.as_ref(), name)?;
        let advertised = self.ls_remote(
            &remote,
            &ListRefsOptions {
                symrefs: true,
                ..Default::default()
            },
            http_factory,
        )?;
        let remote_pairs: Vec<(String, crate::objects::ObjectId)> =
            advertised.iter().map(|r| (r.name.clone(), r.oid)).collect();
        let stale = tracking_refs_gone_in(self.repo, &positive, &remote_pairs)?;
        let mut refs: Vec<String> = stale
            .into_iter()
            .filter(|(local_ref, _)| fetch_specs_bind_local_ref(&specs, local_ref).is_some())
            .map(|(name, _)| name)
            .collect();
        refs.sort_unstable();
        if dry_run || refs.is_empty() {
            return Ok(refs);
        }
        let delete_flags = RefUpdateFlags {
            no_deref: true,
            ..RefUpdateFlags::default()
        };
        let updates: Vec<RefUpdate> = refs
            .iter()
            .map(|refname| RefUpdate {
                name: RefName::from_trusted(refname.as_str()),
                new_value: None,
                expected: Expected::Any,
                reflog: None,
                flags: delete_flags,
            })
            .collect();
        commit_ref_updates_on_store(self.repo.ref_store(), &updates, &[])?;
        Ok(refs)
    }

    /// Set or delete `refs/remotes/<name>/HEAD`.
    ///
    /// [`SetHead::Auto`] queries the remote default branch; [`SetHead::Branch`] sets the symref
    /// to `refs/remotes/<name>/<branch>`. Both require the target tracking ref to exist locally,
    /// matching `git remote set-head`. [`SetHead::Delete`] removes the symref.
    ///
    /// # Errors
    ///
    /// - [`RemoteError::UnknownRemote`] when `name` is not configured.
    /// - [`RemoteError::from`] when the target ref is missing or ref updates fail.
    pub fn set_head(
        &self,
        name: &str,
        mode: SetHead,
        dry_run: bool,
        http_factory: Option<&dyn HttpClientFactory>,
    ) -> crate::error::Result<SetHeadOutcome> {
        let config = self.repo.config().snapshot()?;
        if !has_remote_section(config.as_ref(), name) {
            return Err(RemoteError::UnknownRemote {
                name: name.to_owned(),
            }
            .into());
        }
        let head_ref = format!("refs/remotes/{name}/HEAD");
        let store = self.repo.ref_store();
        let previous_target = crate::refs::read_symbolic_ref_for_repository(self.repo, &head_ref)?;

        let target = match mode {
            SetHead::Delete => {
                let exists = !matches!(
                    store.read_raw(RefNameRef::from_trusted(head_ref.as_str())),
                    Ok(None)
                );
                if !dry_run && exists {
                    crate::refs::delete_ref_on_store(store, &head_ref)?;
                }
                return Ok(SetHeadOutcome {
                    target: None,
                    previous_target,
                    dry_run,
                });
            }
            SetHead::Branch(branch) => {
                let branch = branch.trim().to_owned();
                if branch.is_empty() {
                    return Err(Error::Ref(RefError::Invalid {
                        detail: "branch name required".to_owned(),
                    }));
                }
                format!("refs/remotes/{name}/{branch}")
            }
            SetHead::Auto => {
                let remote = Remote::from_config(config.as_ref(), name)?;
                let advertised = self.ls_remote(
                    &remote,
                    &ListRefsOptions {
                        symrefs: true,
                        ..Default::default()
                    },
                    http_factory,
                )?;
                let branch = head_branch_from_advertisement(&advertised).ok_or_else(|| {
                    RemoteError::Fatal {
                        message: "remote HEAD is not a symref".to_owned(),
                    }
                })?;
                format!("refs/remotes/{name}/{branch}")
            }
        };

        if crate::refs::resolve_ref_in(self.repo, &target).is_err() {
            return Err(Error::Ref(RefError::Invalid {
                detail: format!("Not a valid ref: {target}"),
            }));
        }
        if !dry_run {
            crate::refs::write_symbolic_ref_on_store(
                store,
                self.repo.git_dir(),
                &head_ref,
                &target,
            )?;
        }
        Ok(SetHeadOutcome {
            target: Some(target),
            previous_target,
            dry_run,
        })
    }

    /// Remove remote `name`: drop its config section, remote-tracking refs, and branch upstream keys.
    ///
    /// Tracking refs another remote's fetch refspec also maps to are kept, matching `git remote remove`.
    ///
    /// # Errors
    ///
    /// - [`RemoteError::UnknownRemote`] when no `remote.<name>.*` section exists.
    /// - [`RemoteError::from`] when config or ref updates fail.
    pub fn remove(
        &self,
        name: &str,
        options: RemoveOptions,
    ) -> crate::error::Result<RemoteRemoval> {
        let config = self.repo.config().snapshot()?;
        if !has_remote_section(config.as_ref(), name) {
            return Err(RemoteError::UnknownRemote {
                name: name.to_owned(),
            }
            .into());
        }

        let refs_to_delete = refs_to_delete_for_remote(self.repo, config.as_ref(), name)?;
        let branches_untracked = branches_to_untrack(config.as_ref(), name);
        let mut config_keys_removed = branch_untrack_config_keys(&branches_untracked);
        for branch in branches_with_push_remote(config.as_ref(), name) {
            if !branches_untracked.contains(&branch) {
                config_keys_removed.push(format!("branch.{branch}.pushRemote"));
            }
        }
        if config.value("remote.pushDefault").as_deref() == Some(name) {
            config_keys_removed.push("remote.pushDefault".to_owned());
        }
        for entry in config.entries() {
            if entry.key.starts_with(&format!("remote.{name}.")) {
                config_keys_removed.push(entry.key.clone());
            }
        }
        config_keys_removed.sort_unstable();
        config_keys_removed.dedup();

        if options.dry_run {
            return Ok(RemoteRemoval {
                name: name.to_owned(),
                refs_deleted: refs_to_delete,
                config_keys_removed,
                branches_untracked,
                dry_run: true,
            });
        }

        let path = crate::repo::common_git_dir_for_config(self.repo.git_dir()).join("config");
        let mut file = match ConfigFile::from_path(&path, ConfigScope::Local)? {
            Some(file) => file,
            None => ConfigFile::parse(&path, "", ConfigScope::Local)?,
        };

        for branch in &branches_untracked {
            for suffix in ["remote", "merge"] {
                let key = format!("branch.{branch}.{suffix}");
                file.unset(&key)?;
            }
        }
        for branch in branches_with_push_remote(config.as_ref(), name) {
            file.unset(&format!("branch.{branch}.pushRemote"))?;
        }
        if config.value("remote.pushDefault").as_deref() == Some(name) {
            file.unset("remote.pushDefault")?;
        }

        let delete_flags = RefUpdateFlags {
            no_deref: true,
            ..RefUpdateFlags::default()
        };
        let updates: Vec<RefUpdate> = refs_to_delete
            .iter()
            .map(|refname| RefUpdate {
                name: RefName::from_trusted(refname.as_str()),
                new_value: None,
                expected: Expected::Any,
                reflog: None,
                flags: delete_flags,
            })
            .collect();
        crate::refs::commit_owned_ref_updates_on_store(self.repo.ref_store(), updates)?;

        if !file.remove_section(&format!("remote.{name}"))? {
            return Err(Error::Worktree(WorktreeError::Path {
                detail: format!("could not remove config section remote.{name}"),
            }));
        }
        file.write()?;
        self.repo.reload_config()?;

        Ok(RemoteRemoval {
            name: name.to_owned(),
            refs_deleted: refs_to_delete,
            config_keys_removed,
            branches_untracked,
            dry_run: false,
        })
    }
}

/// How [`RepositoryRemotes::set_head`] updates `refs/remotes/<name>/HEAD`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SetHead {
    /// Query the remote and follow its `HEAD` symref.
    Auto,
    /// Point at `refs/remotes/<name>/<branch>` (short branch name).
    Branch(String),
    /// Delete the local symref.
    Delete,
}

/// Result of [`RepositoryRemotes::set_head`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SetHeadOutcome {
    /// New symref target, or `None` when deleted.
    pub target: Option<String>,
    /// Previous symref target before the update, if any.
    pub previous_target: Option<String>,
    /// Whether ref updates were skipped.
    pub dry_run: bool,
}

fn head_branch_from_advertisement(refs: &[RemoteRef]) -> Option<String> {
    refs.iter()
        .find(|r| r.name == "HEAD")
        .and_then(|r| r.symref_target.as_ref())
        .map(|t| t.strip_prefix("refs/heads/").unwrap_or(t).to_owned())
}

/// Options for [`RepositoryRemotes::remove`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RemoveOptions {
    /// When true, report what would change without writing config or refs.
    pub dry_run: bool,
}

impl RemoveOptions {
    /// Sets [`dry_run`](Self::dry_run).
    #[must_use]
    pub const fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }
}

/// Outcome of removing a remote.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RemoteRemoval {
    /// Removed remote name.
    pub name: String,
    /// Deleted remote-tracking ref names (including `refs/remotes/<name>/HEAD` when removed).
    pub refs_deleted: Vec<String>,
    /// Config keys removed or unset (includes `remote.<name>.*` entries).
    pub config_keys_removed: Vec<String>,
    /// Local branch short names whose upstream keys were cleared.
    pub branches_untracked: Vec<String>,
    /// Whether this was a dry run.
    pub dry_run: bool,
}

/// Branch short names with `branch.<name>.remote` equal to `remote`.
#[must_use]
pub(crate) fn branches_tracking(config: &ConfigSet, remote: &str) -> Vec<String> {
    let mut branches = BTreeSet::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix("branch.") else {
            continue;
        };
        let Some((branch, key)) = rest.rsplit_once('.') else {
            continue;
        };
        if key == "remote" && entry.value.as_deref() == Some(remote) {
            branches.insert(branch.to_owned());
        }
    }
    branches.into_iter().collect()
}

fn branches_to_untrack(config: &ConfigSet, remote: &str) -> Vec<String> {
    branches_tracking(config, remote)
}

fn branches_with_push_remote(config: &ConfigSet, remote: &str) -> Vec<String> {
    let mut branches = BTreeSet::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix("branch.") else {
            continue;
        };
        let Some((branch, key)) = rest.rsplit_once('.') else {
            continue;
        };
        if key.eq_ignore_ascii_case("pushremote") && entry.value.as_deref() == Some(remote) {
            branches.insert(branch.to_owned());
        }
    }
    branches.into_iter().collect()
}

fn branch_untrack_config_keys(branches: &[String]) -> Vec<String> {
    let mut keys = Vec::with_capacity(branches.len() * 2);
    for branch in branches {
        keys.push(format!("branch.{branch}.remote"));
        keys.push(format!("branch.{branch}.merge"));
    }
    keys
}

fn remote_has_fetch_keys(config: &ConfigSet, remote: &str) -> bool {
    let prefix = format!("remote.{remote}.fetch");
    config
        .entries()
        .iter()
        .any(|entry| entry.key.starts_with(&prefix))
}

fn load_remote_fetch_specs(
    config: &ConfigSet,
    remote: &str,
) -> crate::error::Result<Vec<RefspecItem>> {
    let had_fetch_keys = remote_has_fetch_keys(config, remote);
    let mut raw = config.values_all(&format!("remote.{remote}.fetch"));
    raw.retain(|s| !s.trim().is_empty());
    let mut specs = Vec::new();
    for line in raw {
        specs.push(parse_fetch_refspec(&line).map_err(|e| {
            RemoteError::FetchRefspec(FetchRefspecError::InvalidRefspec {
                spec: line.clone(),
                message: e.to_string(),
            })
        })?);
    }
    if !had_fetch_keys && specs.is_empty() {
        specs.push(
            parse_fetch_refspec(&format!("+refs/heads/*:refs/remotes/{remote}/*")).map_err(
                |e| {
                    RemoteError::FetchRefspec(FetchRefspecError::InvalidRefspec {
                        spec: format!("+refs/heads/*:refs/remotes/{remote}/*"),
                        message: e.to_string(),
                    })
                },
            )?,
        );
    }
    Ok(specs)
}

fn ref_tracked_by_fetch(specs: &[RefspecItem], refname: &str) -> bool {
    fetch_specs_bind_local_ref(specs, refname).is_some()
}

fn refs_to_delete_for_remote(
    repo: &Repository,
    config: &ConfigSet,
    remote: &str,
) -> crate::error::Result<Vec<String>> {
    let specs = load_remote_fetch_specs(config, remote)?;
    let other_specs: Vec<Vec<RefspecItem>> = configured_remotes(config)
        .into_iter()
        .map(|r| r.name)
        .filter(|n| n != remote)
        .filter_map(|name| load_remote_fetch_specs(config, &name).ok())
        .collect();

    let all_refs = list_refs_for_repository(repo, "refs/")?;
    let mut refs_to_delete = BTreeSet::new();
    for (refname, _) in all_refs {
        if !refname.starts_with("refs/remotes/") {
            continue;
        }
        if !ref_tracked_by_fetch(&specs, &refname) {
            continue;
        }
        if other_specs
            .iter()
            .any(|other| ref_tracked_by_fetch(other, &refname))
        {
            continue;
        }
        refs_to_delete.insert(refname);
    }
    Ok(refs_to_delete.into_iter().collect())
}

/// Whether `remote.<name>.skipFetchAll` disables [`RepositoryRemotes::fetch_all`].
#[must_use]
pub(crate) fn remote_skip_fetch_all(config: &ConfigSet, remote: &str) -> bool {
    config.bool_with_default(&format!("remote.{remote}.skipFetchAll"), false)
}

/// Remote names in merged config load order (first `remote.<name>.url` wins ordering).
#[must_use]
pub(crate) fn configured_remote_names_in_config_order(config: &ConfigSet) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix("remote.") else {
            continue;
        };
        let Some((name, key)) = rest.rsplit_once('.') else {
            continue;
        };
        if key == "url" && !name.is_empty() && seen.insert(name.to_owned()) {
            names.push(name.to_owned());
        }
    }
    names
}

/// Which URL field [`RepositoryRemotes::set_url`] updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteUrlKind {
    /// `remote.<name>.url` (fetch).
    Fetch,
    /// `remote.<name>.pushurl` (replaces all push URLs with one).
    Push,
}

/// Result of [`RepositoryRemotes::set_url`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UrlChange {
    /// Previous URL for the selected kind, if any.
    pub old: Option<String>,
    /// New URL written (or that would be written when dry-run).
    pub new: String,
}

/// A remote that has a `remote.<name>.*` section in config.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConfiguredRemote {
    /// Remote name (the config subsection).
    pub name: String,
    /// Last `remote.<name>.url` value, or `None` when the section has no URL.
    pub url: Option<String>,
    /// Raw `remote.<name>.pushurl` values from config (may be empty).
    pub push_urls: Vec<String>,
    /// Raw `remote.<name>.fetch` refspecs (empty when unset).
    pub fetch_refspecs: Vec<String>,
    /// Fetch URL after `url.*.insteadOf`, when [`Self::url`] is set.
    pub effective_fetch_url: Option<String>,
    /// Push URL after config rewrites (`insteadOf` only when `pushurl` is set;
    /// otherwise `pushInsteadOf` then `insteadOf`); equals [`Self::effective_fetch_url`] when no push URL is configured.
    pub effective_push_url: Option<String>,
    /// Each [`Self::push_urls`] entry after `insteadOf` only (empty when there are no push URLs).
    pub effective_push_urls: Vec<String>,
}

fn configured_remote_from_config(config: &ConfigSet, name: String) -> ConfiguredRemote {
    let url = config.value(&format!("remote.{name}.url"));
    let mut fetch_refspecs = config.values_all(&format!("remote.{name}.fetch"));
    fetch_refspecs.retain(|s| !s.trim().is_empty());
    let push_urls: Vec<String> = config
        .values_all(&format!("remote.{name}.pushurl"))
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect();
    let effective_push_urls: Vec<String> = push_urls
        .iter()
        .map(|raw| url_rewrite::rewrite_instead_of_url(config, raw.as_str()))
        .collect();
    let explicit_pushurl = config
        .value(&format!("remote.{name}.pushurl"))
        .filter(|u| !u.trim().is_empty());
    let (effective_fetch_url, effective_push_url) = match url.as_deref().filter(|u| !u.is_empty()) {
        Some(raw) => {
            let effective_fetch_url = url_rewrite::rewrite_fetch_url(config, raw);
            let push_source = explicit_pushurl.clone().unwrap_or_else(|| raw.to_owned());
            let effective_push_url = if explicit_pushurl.is_some() {
                url_rewrite::rewrite_instead_of_url(config, push_source.as_str())
            } else {
                url_rewrite::rewrite_push_url(config, push_source.as_str())
            };
            (Some(effective_fetch_url), Some(effective_push_url))
        }
        None => {
            let effective_push_url = push_urls
                .first()
                .map(|raw| url_rewrite::rewrite_instead_of_url(config, raw.as_str()));
            (None, effective_push_url)
        }
    };
    ConfiguredRemote {
        name,
        url,
        push_urls,
        fetch_refspecs,
        effective_fetch_url,
        effective_push_url,
        effective_push_urls,
    }
}

/// Every remote with at least one `remote.<name>.*` key, sorted by name.
///
/// This is the set Git treats as configured remotes (for listing and for refusing to
/// add a duplicate), which is wider than [`configured_remote_names`].
#[must_use]
pub(crate) fn configured_remotes(config: &ConfigSet) -> Vec<ConfiguredRemote> {
    let mut names = BTreeSet::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix("remote.") else {
            continue;
        };
        if let Some((name, _key)) = rest.rsplit_once('.') {
            names.insert(name);
        }
    }
    names
        .into_iter()
        .map(|name| configured_remote_from_config(config, name.to_owned()))
        .collect()
}

/// Whether any `remote.<name>.*` key exists (membership in `configured_remotes`).
pub fn has_remote_section(config: &ConfigSet, name: &str) -> bool {
    config.entries().iter().any(|entry| {
        entry
            .key
            .strip_prefix("remote.")
            .and_then(|rest| rest.rsplit_once('.'))
            .is_some_and(|(section, _key)| section == name)
    })
}

/// Whether the repository-local config defines `remote.<name>.*`.
pub(crate) fn has_local_remote_section(config: &ConfigSet, name: &str) -> bool {
    config.entries().iter().any(|entry| {
        entry.scope == ConfigScope::Local
            && entry
                .key
                .strip_prefix("remote.")
                .and_then(|rest| rest.rsplit_once('.'))
                .is_some_and(|(section, _key)| section == name)
    })
}

/// Collect remote subsection names that declare a `url` key.
#[must_use]
pub(crate) fn configured_remote_names(config: &ConfigSet) -> Vec<String> {
    let mut names = BTreeSet::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix("remote.") else {
            continue;
        };
        let Some((name, key)) = rest.rsplit_once('.') else {
            continue;
        };
        if key == "url" && !name.is_empty() {
            names.insert(name.to_owned());
        }
    }
    names.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::{
        configured_remote_names, configured_remote_names_in_config_order, configured_remotes,
        has_remote_section, remote_skip_fetch_all, ConfiguredRemote,
    };
    use crate::config::{ConfigFile, ConfigScope, ConfigSet};
    use crate::remote::RemoteError;
    use crate::repo::{InitOptions, Repository};

    fn config_set(text: &str) -> ConfigSet {
        let file = ConfigFile::parse(std::path::Path::new("cfg"), text, ConfigScope::Local)
            .expect("parse");
        let mut set = ConfigSet::new();
        set.merge(&file);
        set
    }

    #[test]
    fn configured_remotes_include_sections_without_url() {
        let set = config_set(
            "[remote \"zeta\"]\n\turl = /tmp/z.git\n[remote \"team.prod\"]\n\tfetch = +refs/heads/*:refs/remotes/team.prod/*\n[remote \"zeta\"]\n\turl = /tmp/z2.git\n",
        );
        assert_eq!(
            configured_remotes(&set),
            vec![
                ConfiguredRemote {
                    name: "team.prod".to_owned(),
                    url: None,
                    push_urls: vec![],
                    fetch_refspecs: vec!["+refs/heads/*:refs/remotes/team.prod/*".to_owned()],
                    effective_fetch_url: None,
                    effective_push_url: None,
                    effective_push_urls: vec![],
                },
                ConfiguredRemote {
                    name: "zeta".to_owned(),
                    url: Some("/tmp/z2.git".to_owned()),
                    push_urls: vec![],
                    fetch_refspecs: vec![],
                    effective_fetch_url: Some("/tmp/z2.git".to_owned()),
                    effective_push_url: Some("/tmp/z2.git".to_owned()),
                    effective_push_urls: vec![],
                },
            ]
        );
        assert_eq!(configured_remote_names(&set), vec!["zeta".to_owned()]);
        assert!(has_remote_section(&set, "team.prod"));
        assert!(has_remote_section(&set, "zeta"));
        assert!(!has_remote_section(&set, "team"));
    }

    #[test]
    fn remote_name_validation_follows_tracking_ref_rules() {
        use crate::remote::is_valid_remote_name;
        for ok in ["origin", "team.prod", "a/b", "up-stream"] {
            assert!(is_valid_remote_name(ok), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a..b",
            "has space",
            "x:y",
            "star*",
            "end.lock",
        ] {
            assert!(!is_valid_remote_name(bad), "{bad}");
        }
    }

    #[test]
    fn add_writes_url_and_default_fetch_refspec() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(dir.path(), &InitOptions::default()).expect("init");
        repo.remotes()
            .add("upstream", "https://example.com/r.git")
            .expect("add");
        let config = repo.config().snapshot().expect("config");
        assert_eq!(
            config.value("remote.upstream.url").as_deref(),
            Some("https://example.com/r.git")
        );
        assert_eq!(
            config.values_all("remote.upstream.fetch"),
            vec!["+refs/heads/*:refs/remotes/upstream/*".to_owned()]
        );
        assert_eq!(repo.remotes().list().expect("list"), vec!["upstream"]);
    }

    #[test]
    fn add_rejects_existing_and_invalid_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(dir.path(), &InitOptions::default()).expect("init");
        repo.remotes().add("origin", "/tmp/a.git").expect("add");
        assert!(matches!(
            repo.remotes().add("origin", "/tmp/b.git"),
            Err(crate::error::Error::Remote(RemoteError::RemoteExists { name })) if name == "origin"
        ));
        assert!(matches!(
            repo.remotes().add("bad name", "/tmp/b.git"),
            Err(crate::error::Error::Remote(RemoteError::InvalidRemoteName { name })) if name == "bad name"
        ));
        assert_eq!(
            repo.config()
                .snapshot()
                .expect("config")
                .get("remote.origin.url")
                .unwrap()
                .as_deref(),
            Some("/tmp/a.git")
        );
    }

    #[test]
    fn add_origin_if_none_only_adds_to_a_repository_without_remotes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(dir.path(), &InitOptions::default()).expect("init");
        assert!(repo
            .remotes()
            .add_origin_if_none("https://h/me/a.git")
            .expect("first"));
        assert!(!repo
            .remotes()
            .add_origin_if_none("https://h/me/b.git")
            .expect("second"));
        assert_eq!(
            repo.config()
                .snapshot()
                .expect("config")
                .get("remote.origin.url")
                .unwrap()
                .as_deref(),
            Some("https://h/me/a.git")
        );

        let other = tempfile::tempdir().expect("tempdir");
        let (repo, _) = Repository::init(other.path(), &InitOptions::default()).expect("init");
        repo.remotes().add("upstream", "/tmp/u.git").expect("add");
        assert!(!repo
            .remotes()
            .add_origin_if_none("https://h/me/a.git")
            .expect("with upstream"));
        assert_eq!(repo.remotes().list().expect("list"), ["upstream"]);
    }

    #[test]
    fn configured_remote_names_in_config_order_preserves_file_order() {
        let file = ConfigFile::parse(
            std::path::Path::new("cfg"),
            r#"[remote "second"]
	url = /tmp/second.git
[remote "first"]
	url = /tmp/first.git
"#,
            ConfigScope::Local,
        )
        .expect("parse");
        let mut set = ConfigSet::new();
        set.merge(&file);
        assert_eq!(
            configured_remote_names_in_config_order(&set),
            vec!["second".to_owned(), "first".to_owned()]
        );
    }

    #[test]
    fn remote_skip_fetch_all_reads_config() {
        let file = ConfigFile::parse(
            std::path::Path::new("cfg"),
            r#"[remote "skipme"]
	url = /tmp/x.git
	skipFetchAll = true
"#,
            ConfigScope::Local,
        )
        .expect("parse");
        let mut set = ConfigSet::new();
        set.merge(&file);
        assert!(remote_skip_fetch_all(&set, "skipme"));
        assert!(!remote_skip_fetch_all(&set, "other"));
    }

    #[test]
    fn configured_remote_names_parses_dotted_subsections() {
        let file = ConfigFile::parse(
            std::path::Path::new("cfg"),
            r#"[remote "team.prod"]
	url = /tmp/upstream.git
[remote "origin"]
	url = /tmp/origin.git
"#,
            ConfigScope::Local,
        )
        .expect("parse");
        let mut set = ConfigSet::new();
        set.merge(&file);
        let names = configured_remote_names(&set);
        assert!(names.contains(&"team.prod".to_owned()));
        assert!(names.contains(&"origin".to_owned()));
    }
}
