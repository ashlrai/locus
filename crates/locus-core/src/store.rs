//! Local control-plane store under `~/.locus/` (or `LOCUS_HOME`).

use crate::approval::{
    args_digest, mint_approval_id, validate_approval_id, ApprovalAuthority, ApprovalRecord,
    ApprovalStatus,
};
use crate::authority_anchor::{self, ValidationMode};
use crate::autopin::{self, AutoPinTarget};
#[cfg(all(test, unix))]
use crate::autopin_write::write_default_binding_with_sync;
use crate::autopin_write::{read_locus_toml_nofollow, write_default_binding};
use crate::binding::{validate_name_component, Binding, BindingSummary, ProviderBinding};
use crate::config::{self, LocusConfig};
use crate::credential::{credential_metadata, CredentialMetadata};
use crate::engagement::{
    self, client_binding_template, close_checklist, engagement_readme, EngagementCloseResult,
    EngagementMeta,
};
use crate::error::{LocusError, Result};
use crate::graph::{
    decrypt_graph, encrypt_graph, source_host, GraphEnvelope, GraphExportResult, GraphImportResult,
    GraphListEntry, GraphMeta, WorkspaceTemplate,
};
use crate::seal::SealKey;
use crate::session::{
    binding_fingerprint, parse_ttl, PinSource, Session, SessionAuthority, SessionBackingType,
    SessionMode,
};
use crate::ticket::{self, CapabilityTicket};
use crate::workspace::{find_workspace, WorkspaceConfig};
use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Home directory permissions (unix): [`Store::open`] creates a missing
/// `$LOCUS_HOME` with mode 0700. An existing home that is a real directory
/// owned by the current user has its group and other bits cleared (0700).
/// A home owned by another user is left as is. If `$LOCUS_HOME` is a
/// symlink, it is not chmod'ed through; the target's mode is the user's
/// choice. Files with secrets are additionally created 0600.
///
/// Layout:
/// ```text
/// $LOCUS_HOME/
///   config.toml
///   daemon.key          # seal key hex (0600)
///   bindings/*.toml
///   workspaces/*.toml   # workspace templates for graph share
///   sessions/active.json
///   workers/<session_id>/
///   audit/events.jsonl
///   approvals/{id}.json
///   engagements/<alias>.json
///   archives/<alias>-<date>.jsonl
///   trust/adapter-keys.toml  # adapter registry trust pins (0600; lazy)
/// ```
/// Create `home` as 0700 if missing, and tighten an existing home owned by the
/// current user to 0700. Never chmods through a symlink. See [`Store`].
///
/// Creation uses a recursive `DirBuilder` with mode 0700, so any missing
/// parent directories are also created as 0700 (before umask).
///
/// Tightening is fd-based to avoid a lstat-then-chmod race: the home is opened
/// with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, then `fstat` and
/// `fchmod` act on that fd. A symlinked home fails the open with `ELOOP` (or
/// `ENOTDIR` on some platforms) and is skipped with a warning.
/// The active pin was not minted by a local operator (`locus enter`/`pin`):
/// a CI, run, or delegated session cannot drive the control plane.
fn local_control_required(operation: &str) -> LocusError {
    LocusError::msg(format!(
        "{operation} requires an authenticated local-control session: the active pin was minted \
         for a CI, run, or delegated session, which cannot drive the control plane — \
         human re-pin required: `locus leave --force`, then `locus enter <alias>` from an operator shell"
    ))
}

/// The seal key file exists but does not hold a key. Pins sealed with the lost
/// key cannot be verified again, so the fix mints a new one and re-pins. The
/// text never quotes the file (a hex parse error would echo a key character).
fn seal_key_corrupt(path: &Path) -> LocusError {
    let p = path.display();
    LocusError::msg(format!(
        "seal key {p} is corrupt (expected 64 hex characters): it was edited or truncated, so \
         existing pins can no longer be verified — move it aside with `mv {p} {p}.bad`, run \
         `locus init` to mint a new key, then `locus enter <alias>`"
    ))
}

/// The seal key exists but cannot be read (usually ownership or mode). Names
/// the file and the mode it needs; the key itself is never quoted.
fn seal_key_unreadable(path: &Path, io: &std::io::Error) -> LocusError {
    let p = path.display();
    let reason = crate::error::io_reason(io);
    LocusError::msg(format!(
        "seal key {p} could not be read: {reason}; Locus cannot verify or seal pins without it — \
         it must be a file you own with mode 0600: check it with `ls -l {p}`, then restore it with `chmod 600 {p}`"
    ))
}

/// An I/O failure creating or opening the Locus home: name the path, the OS
/// reason, and how to point Locus at a usable directory.
fn home_unusable_error(home: &Path, io: &std::io::Error) -> LocusError {
    LocusError::msg(format!(
        "cannot use Locus home {}: {io} — it must be a directory you own and can write; \
         check it with `ls -ld {}`, or point Locus at another one with \
         `export LOCUS_HOME=\"$HOME/.locus\"` and run `locus init`",
        home.display(),
        home.display()
    ))
}

fn ensure_private_home(home: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if fs::symlink_metadata(home).is_err() {
            match fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(home)
            {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        match tighten_home_fd(home, euid)? {
            HomeTighten::Symlink => {
                eprintln!(
                    "locus: warning: LOCUS_HOME {} is a symlink; not tightening permissions",
                    home.display()
                );
                // It must still resolve to a directory.
                fs::create_dir_all(home)?;
            }
            HomeTighten::OtherOwner(owner) => {
                eprintln!(
                    "locus: warning: LOCUS_HOME {} is owned by uid {owner}, not {euid}; not tightening permissions",
                    home.display()
                );
            }
            HomeTighten::Tightened | HomeTighten::AlreadyPrivate => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(home)?;
        Ok(())
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum HomeTighten {
    Tightened,
    AlreadyPrivate,
    Symlink,
    OtherOwner(u32),
}

/// Open `home` without following symlinks and tighten it to 0700 via the fd
/// when it is owned by `euid` and has any group/other bits set.
#[cfg(unix)]
fn tighten_home_fd(home: &Path, euid: u32) -> std::io::Result<HomeTighten> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(home)
    {
        Ok(f) => f,
        Err(e) => {
            let code = e.raw_os_error();
            if code == Some(libc::ELOOP) {
                return Ok(HomeTighten::Symlink);
            }
            if code == Some(libc::ENOTDIR)
                && fs::symlink_metadata(home)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
            {
                return Ok(HomeTighten::Symlink);
            }
            return Err(e);
        }
    };
    let meta = file.metadata()?; // fstat on the fd
    if meta.uid() != euid {
        return Ok(HomeTighten::OtherOwner(meta.uid()));
    }
    if meta.mode() & 0o077 == 0 {
        return Ok(HomeTighten::AlreadyPrivate);
    }
    // SAFETY: fd is valid for the lifetime of `file`.
    let rc = unsafe { libc::fchmod(file.as_raw_fd(), 0o700) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(HomeTighten::Tightened)
}

/// Files [`Store::engagement_init`] would write, from its read-only preflight.
#[derive(Debug, Clone)]
pub struct EngagementInitPlan {
    pub binding_path: PathBuf,
    pub meta_path: PathBuf,
    pub workspace_path: Option<PathBuf>,
    pub readme_path: Option<PathBuf>,
}

/// Result of [`Store::resolve_pin`]: what a pin would bind, without pinning.
#[derive(Debug, Clone)]
pub struct PinResolution {
    pub binding: Binding,
    /// Extra namespaced aliases (primary excluded, deduplicated).
    pub namespaces: Vec<String>,
    pub namespace_fps: Vec<String>,
    /// The `.locus.toml` that governed the allowlist check, if any.
    pub workspace: Option<(PathBuf, WorkspaceConfig)>,
    /// Effective TTL after the `policy.max_ttl` cap.
    pub ttl: Duration,
    /// `flag` | `binding_default` | `max_ttl`.
    pub ttl_source: &'static str,
    /// `--force` let a binding outside `allowed_bindings` through.
    pub workspace_override: bool,
}

pub struct Store {
    home: PathBuf,
    /// Opened with [`Store::open_existing`]: never mint a seal key.
    existing_only: bool,
    /// The seal key as first resolved by this store. `Store::open` already
    /// mints-or-reads `daemon.key` once; before this cache every
    /// `seal_key()` repeated the stat + open + read + hex parse — several
    /// times inside one `whoami`/`exec`, and on every locus-mcp request.
    /// Clones share the entry (same home ⇒ same key). `existing_only`
    /// stores never populate it: their per-call strict file check is kept.
    /// `daemon.key` has no runtime rotation path, so a process's cached key
    /// is current; the authority broker remains the per-call live check.
    seal_key: std::sync::Arc<std::sync::OnceLock<SealKey>>,
}

// Hand-rolled: `seal_key` holds secret material and must never be printed.
impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("home", &self.home)
            .field("existing_only", &self.existing_only)
            .finish_non_exhaustive()
    }
}

impl Clone for Store {
    fn clone(&self) -> Self {
        Self {
            home: self.home.clone(),
            existing_only: self.existing_only,
            seal_key: self.seal_key.clone(),
        }
    }
}

/// A pinned session with each of its bindings, keyed by alias in
/// [`Session::all_aliases`] order (primary first): see
/// [`Store::check_drift_and_freeze_checked`].
pub type PinnedBindings = (Session, Vec<(String, Binding)>);

/// One read of the active pin for `status` / `whoami`: see [`Store::check_pin`].
#[derive(Debug)]
pub struct PinCheck {
    /// The pin as stored (after any freeze the drift check wrote).
    pub session: Session,
    /// Seal HMAC verifies and the session has not expired.
    pub seal_ok: bool,
    /// What [`Store::whoami`] returns for this pin.
    pub whoami: Result<Whoami>,
}

#[derive(Debug, Clone)]
pub struct ResolvedSession {
    pub session: Session,
    pub path: PathBuf,
    pub backing_type: SessionBackingType,
}

impl Store {
    pub fn open_default() -> Result<Self> {
        let home = locus_home()?;
        Self::open(home)
    }

    pub fn open(home: impl Into<PathBuf>) -> Result<Self> {
        let home = home.into();
        let home = Self::prepare_home(&home).map_err(|e| match e {
            LocusError::Io(io) => home_unusable_error(&home, &io),
            other => other,
        })?;
        let s = Self {
            home,
            existing_only: false,
            seal_key: std::sync::Arc::new(std::sync::OnceLock::new()),
        };
        // Ensure seal key exists
        let _ = s.seal_key()?;
        Ok(s)
    }

    /// Create (0700) and canonicalize the home and its subdirectories.
    fn prepare_home(home: &Path) -> Result<PathBuf> {
        ensure_private_home(home)?;
        let home = fs::canonicalize(home)?;
        for dir in [
            "bindings",
            "workspaces",
            "sessions",
            "workers",
            "audit",
            "approvals",
            "engagements",
            "archives",
            "runtime",
        ] {
            // `create_dir_all` issues a failing mkdir before it stats an
            // existing directory; the steady state is "already there", so
            // probe first (one stat instead of mkdir + stat, nine times per
            // open, which every MCP request pays).
            let path = home.join(dir);
            if !path.is_dir() {
                fs::create_dir_all(&path)?;
            }
        }
        Ok(home)
    }

    /// Open an initialized home without creating, chmod-ing or minting
    /// anything (`locus … --dry-run`). [`Store::open`] makes the home, its
    /// subdirectories and the seal key; a plan must not. Fails when the home
    /// or its seal key is missing.
    pub fn open_existing(home: impl Into<PathBuf>) -> Result<Self> {
        let home = home.into();
        let not_initialized = || {
            LocusError::msg(format!(
                "{} is not initialized (no seal key): run `locus quickstart` (or `locus init`) to create it, or point LOCUS_HOME at an initialized home",
                home.display()
            ))
        };
        // Canonicalize first so the key is checked where it will be read.
        let canonical = fs::canonicalize(&home).map_err(|_| not_initialized())?;
        let s = Self {
            home: canonical,
            existing_only: true,
            seal_key: std::sync::Arc::new(std::sync::OnceLock::new()),
        };
        if !s.seal_key_path().exists() && fs::symlink_metadata(s.seal_key_path()).is_err() {
            return Err(not_initialized());
        }
        // Refuses symlinks, non-regular files, foreign owners and group or
        // other access; never generates.
        s.seal_key_existing()?;
        Ok(s)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn bindings_dir(&self) -> PathBuf {
        bindings_dir(&self.home)
    }

    pub fn workspaces_dir(&self) -> PathBuf {
        workspaces_dir(&self.home)
    }

    pub fn approvals_dir(&self) -> PathBuf {
        approvals_dir(&self.home)
    }

    pub fn engagements_dir(&self) -> PathBuf {
        engagements_dir(&self.home)
    }

    pub fn archives_dir(&self) -> PathBuf {
        archives_dir(&self.home)
    }

    pub fn sessions_dir(&self) -> PathBuf {
        sessions_dir(&self.home)
    }

    pub fn workers_dir(&self) -> PathBuf {
        workers_dir(&self.home)
    }

    pub fn config_path(&self) -> PathBuf {
        config::config_path(&self.home)
    }

    pub fn seal_key_path(&self) -> PathBuf {
        seal_key_path(&self.home)
    }

    pub fn active_session_path(&self) -> PathBuf {
        sessions_dir(&self.home).join("active.json")
    }

    pub fn audit_path(&self) -> PathBuf {
        audit_events_path(&self.home)
    }

    /// Load `$LOCUS_HOME/config.toml` (defaults if missing).
    pub fn load_config(&self) -> LocusConfig {
        config::load_config(&self.home)
    }

    /// Persist config.toml.
    pub fn save_config(&self, cfg: &LocusConfig) -> Result<PathBuf> {
        self.require_local_control("save config")?;
        config::save_config(&self.home, cfg)
    }

    pub fn seal_key(&self) -> Result<SealKey> {
        if self.existing_only {
            return self.seal_key_existing();
        }
        if let Some(key) = self.seal_key.get() {
            return Ok(key.clone());
        }
        let path = self.seal_key_path();
        let key = if path.exists() {
            let hex = fs::read_to_string(&path).map_err(|e| seal_key_unreadable(&path, &e))?;
            SealKey::from_hex(hex.trim()).map_err(|_| seal_key_corrupt(&path))?
        } else {
            let key = SealKey::generate();
            crate::fs_atomic::write_private(&path, key.to_hex().as_bytes())?;
            key
        };
        // `set` can only lose to a same-process racing open; the winner read
        // or minted the same path a syscall earlier, so reuse its key.
        Ok(self.seal_key.get_or_init(|| key).clone())
    }

    /// Read the existing seal key without ever generating one. Opens with
    /// `O_NOFOLLOW` and checks the opened file (fstat, so no TOCTOU between
    /// check and read): regular file, owned by the effective uid, no group or
    /// other permission bits.
    pub fn seal_key_existing(&self) -> Result<SealKey> {
        use std::io::Read as _;
        let path = self.seal_key_path();
        let p = path.display();
        // Each refusal says what is wrong with the key file and the command
        // that fixes it; none of them echoes key material.
        let refused =
            |what: &str, fix: &str| LocusError::msg(format!("seal key {p} {what} — {fix}"));
        let unopenable = |e: &std::io::Error| {
            if e.kind() == std::io::ErrorKind::NotFound {
                refused(
                    "is missing: this Locus home is not initialized",
                    "run `locus quickstart` (or `locus init`) to create it",
                )
            } else {
                refused(
                    &format!("is unreadable: {e}"),
                    &format!("it must be a file you own with mode 0600; check it with `ls -l {p}`"),
                )
            }
        };
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
                .map_err(|e| {
                    if e.raw_os_error() == Some(libc::ELOOP) {
                        refused(
                            "is a symlink: Locus never follows a symlinked seal key",
                            &format!("see where it points with `ls -l {p}`, then replace the link with the real key file"),
                        )
                    } else {
                        unopenable(&e)
                    }
                })?;
            let meta = file.metadata()?;
            if !meta.file_type().is_file() {
                return Err(refused(
                    "is not a regular file",
                    &format!("inspect it with `ls -l {p}`, move it aside, then run `locus init` and `locus enter <alias>`"),
                ));
            }
            // SAFETY: geteuid has no preconditions and cannot fail.
            if meta.uid() != unsafe { libc::geteuid() } {
                return Err(refused(
                    "is not owned by the current user: Locus only trusts a key you own",
                    &format!("check the owner with `ls -l {p}`, then run locus as that user or take the file over with `sudo chown \"$(id -un)\" {p}`"),
                ));
            }
            if meta.mode() & 0o077 != 0 {
                return Err(refused(
                    "is readable by group or others (it must be mode 0600)",
                    &format!("fix it with `chmod 600 {p}`"),
                ));
            }
            file
        };
        #[cfg(not(unix))]
        let mut file = fs::File::open(&path).map_err(|e| unopenable(&e))?;
        let mut hex = String::new();
        file.by_ref().take(4096).read_to_string(&mut hex)?;
        SealKey::from_hex(hex.trim()).map_err(|_| seal_key_corrupt(&path))
    }

    fn issue_session_authority(
        &self,
        session: &Session,
    ) -> Result<crate::session::SessionAuthorityAnchor> {
        let backing_type = session
            .backing
            .as_ref()
            .map(|backing| backing.backing_type)
            .ok_or(LocusError::InvalidSeal)?;
        authority_anchor::issue(
            &self.home,
            &session.session_id,
            backing_type.as_str(),
            &session.authority_subject_digest(),
        )
    }

    fn validate_session_authority(&self, session: &Session) -> Result<ValidationMode> {
        session.verify_authority_shape()?;
        let lease = session
            .authority_anchor
            .as_ref()
            .ok_or(LocusError::LegacySessionSeal)?;
        let backing_type = session
            .backing
            .as_ref()
            .map(|backing| backing.backing_type)
            .ok_or(LocusError::InvalidSeal)?;
        authority_anchor::validate(
            &self.home,
            lease,
            &session.session_id,
            backing_type.as_str(),
            &session.authority_subject_digest(),
        )
    }

    fn revoke_session_authority(&self, session: &Session) -> Result<()> {
        let Some(lease) = session.authority_anchor.as_ref() else {
            return Ok(());
        };
        let Some(backing_type) = session.backing.as_ref().map(|backing| backing.backing_type)
        else {
            return Ok(());
        };
        authority_anchor::revoke(
            &self.home,
            lease,
            &session.session_id,
            backing_type.as_str(),
        )
    }

    pub fn grant_executor_capability(&self, session: &Session) -> Result<String> {
        session.verify_authority_shape()?;
        let lease = session
            .authority_anchor
            .as_ref()
            .ok_or(LocusError::LegacySessionSeal)?;
        let backing_type = session
            .backing
            .as_ref()
            .map(|backing| backing.backing_type)
            .ok_or(LocusError::InvalidSeal)?;
        authority_anchor::grant_executor(
            &self.home,
            lease,
            &session.session_id,
            backing_type.as_str(),
            &session.authority_subject_digest(),
        )
    }

    /// Authenticate the operator control capability and, when a session is
    /// selected, verify its exact sealed backing and live broker generation.
    pub fn require_local_control(&self, operation: &str) -> Result<()> {
        authority_anchor::authorize_control(&self.home)?;
        let Some(resolved) = self.resolve_active_session()? else {
            return Ok(());
        };
        // An authentic but expired `active.json` pin carries no authority any
        // more: treat it exactly like an absent pin (the capability above is
        // still required). An explicit LOCUS_SESSION_ID keeps the strict path.
        if resolved.backing_type == SessionBackingType::Active
            && !explicit_session_selected()
            && self.is_expired_authentic(&resolved.session)?
        {
            return Ok(());
        }
        resolved.session.verify_seal(&self.seal_key()?)?;
        self.validate_session_authority(&resolved.session)?;
        if resolved.session.authority != SessionAuthority::LocalControl {
            return Err(local_control_required(operation));
        }
        Ok(())
    }

    /// [`Store::require_local_control`] for an operation that overwrites
    /// `active.json` (`locus enter`, quickstart's first pin).
    ///
    /// Identical gate, with one narrow difference: when the pin being replaced
    /// is the `active.json` session and its broker generation is dead (the
    /// shell that pinned it exited, so the broker epoch moved on), that dead
    /// generation does not block its own replacement. Everything else stays
    /// fail closed:
    ///
    /// - the control capability must pass the `locus leave --force` verifier
    ///   ([`authority_anchor::authorize_control_teardown`], no `--no-verifier`
    ///   escape) BEFORE any new broker starts, and then authenticate against
    ///   a live, current broker ([`authority_anchor::authorize_control`]);
    /// - an explicit `LOCUS_SESSION_ID` selection gets the full strict check;
    /// - the old session's seal must verify and its sealed authority must be
    ///   local control;
    /// - only an anchor mismatch or an unavailable anchor is tolerated; it
    ///   returns the dead session id and reason so the pin that replaces it
    ///   is audited (`session.replace_stale`).
    ///
    /// Replacing a *live* pin needs nothing beyond the capability today, so a
    /// dead pin no longer demands more than a live one (it used to force
    /// `locus leave --force` first, which is the same capability).
    pub fn require_local_control_to_replace_active(
        &self,
        operation: &str,
    ) -> Result<Option<(String, String)>> {
        if explicit_session_selected() {
            return self.require_local_control(operation).map(|()| None);
        }
        let Some(resolved) = self.resolve_active_session()? else {
            return authority_anchor::authorize_control(&self.home).map(|()| None);
        };
        let session = &resolved.session;
        // Expiry is not a dead-broker recovery case. Preserve the pin until
        // the operator explicitly clears it with `locus leave --force`.
        session.verify_seal(&self.seal_key()?)?;
        if session.authority != SessionAuthority::LocalControl {
            return Err(local_control_required(operation));
        }
        // Authenticate the capability BEFORE classifying the old pin, and
        // before any new broker can start under the presented capability:
        // the `locus leave --force` verifier (no `--no-verifier` escape)
        // pings a live broker with it, or, when no broker answers, checks it
        // against the persisted operator capability. Then the normal
        // live-broker gate. A wrong capability is refused here whether the
        // old pin is live or dead.
        authority_anchor::authorize_control_teardown(&self.home, false)?;
        authority_anchor::authorize_control(&self.home)?;
        match self.validate_session_authority(session) {
            Ok(_) => Ok(None),
            Err(
                e @ (LocusError::AuthorityAnchorMismatch
                | LocusError::AuthorityAnchorUnavailable(_)),
            ) => Ok(Some((session.session_id.clone(), e.to_string()))),
            Err(e) => Err(e),
        }
    }

    /// True only for a session whose seal verifies (current version,
    /// local-control authority) and whose TTL has passed. Such a pin grants
    /// nothing and may be cleared as if absent. Replacement still checks expiry.
    fn is_expired_authentic(&self, session: &Session) -> Result<bool> {
        Ok(session.is_expired()
            && session.authority == SessionAuthority::LocalControl
            && session.seal_authentic(&self.seal_key()?))
    }

    /// Self-renew the live `active.json` pin (`locus renew`).
    ///
    /// Extends `expires_at` to `min(now + policy.max_ttl, pinned_at +
    /// policy.max_session_lifetime)`. `pinned_at` is the original human pin
    /// and is never moved, so the total lifetime is bounded. Fail closed:
    ///
    /// - requires the operator control capability;
    /// - never applies to an explicit `LOCUS_SESSION_ID` (CI / run) session;
    /// - the pin must be live: seal valid, unexpired, unfrozen, local control;
    /// - its authority generation must be the broker's current one (a stale
    ///   or restored record is refused with `human re-pin required`);
    /// - the binding's id and fingerprint (and every namespace's) must still
    ///   match, so renew never crosses an identity change;
    /// - `policy.max_session_lifetime` must be set (renew is opt-in) and the
    ///   new expiry must actually extend the pin.
    ///
    /// The renewed record keeps session id, binding, alias, principal and
    /// pinned_at. Because the broker subject covers `expires_at`, the broker
    /// issues the next generation for the same session (the old generation
    /// is superseded atomically by the broker). Audit op: `session.renew`.
    pub fn renew_active(&self) -> Result<RenewOutcome> {
        authority_anchor::authorize_control(&self.home)?;
        if explicit_session_selected() {
            return Err(LocusError::msg(
                "cannot renew: LOCUS_SESSION_ID selects a CI or run session, and `locus renew` \
                 only extends the pin made by `locus enter` — run `unset LOCUS_SESSION_ID`, then \
                 `locus renew` (CI and run sessions are re-minted by `locus ci run` / `locus run`, \
                 not renewed)",
            ));
        }
        let Some(mut session) = self.read_active_session_file()? else {
            return Err(LocusError::msg(
                "no active pin to renew; pin with `locus enter <alias>`",
            ));
        };
        let key = self.seal_key()?;
        if self.is_expired_authentic(&session)? {
            return Err(LocusError::msg(format!(
                "pin expired at {}; renew only extends a live pin. Clear it with \
                 `locus leave --force`, then `locus enter {}` (human re-pin required)",
                session.expires_at.to_rfc3339(),
                session.binding_alias
            )));
        }
        session.verify(&key)?;
        if session.authority != SessionAuthority::LocalControl {
            return Err(local_control_required("renew"));
        }
        self.validate_session_authority(&session)?;

        let binding = self.load_binding(&session.binding_alias)?;
        renew_identity_check(self, &session, &binding)?;
        let (new_expiry, lifetime_ends_at, capped_by) = renew_bounds(&session, &binding)?;
        let previous_expires_at = session.expires_at;
        let previous_generation = session.authority_anchor.as_ref().map(|a| a.generation);
        let previous_seal = session.seal.clone();
        session.expires_at = new_expiry;
        session.authority_anchor = Some(self.issue_session_authority(&session)?);
        session.reseal(&key);
        let path = self.active_session_path();
        self.commit_renew(&path, &previous_seal, &session)?;
        self.audit(
            "session.renew",
            &session.binding_alias,
            Some(serde_json::json!({
                "session_id": session.session_id,
                "previous_expires_at": previous_expires_at.to_rfc3339(),
                "expires_at": session.expires_at.to_rfc3339(),
                "lifetime_ends_at": lifetime_ends_at.to_rfc3339(),
                "capped_by": capped_by,
                "previous_generation": previous_generation,
                "generation": session.authority_anchor.as_ref().map(|a| a.generation),
            })),
        )?;
        Ok(RenewOutcome {
            session,
            previous_expires_at,
            lifetime_ends_at,
            capped_by,
        })
    }

    /// Write a renewed pin only if `active.json` still holds the exact record
    /// renew started from (same seal). Without this, a `locus leave` or
    /// `locus enter` that lands during renew's broker round trips is silently
    /// undone: the broker's single active slot is re-issued to the old
    /// session and the old record is written back over the new state. On a
    /// mismatch the generation renew just issued is revoked (fail closed) and
    /// nothing is written.
    fn commit_renew(&self, path: &Path, previous_seal: &str, renewed: &Session) -> Result<()> {
        let unchanged = matches!(
            self.read_active_session_file(),
            Ok(Some(ref cur)) if cur.seal == previous_seal
        );
        if !unchanged {
            let _ = self.revoke_session_authority(renewed);
            self.audit(
                "session.renew_aborted",
                &renewed.binding_alias,
                Some(serde_json::json!({
                    "session_id": renewed.session_id,
                    "reason": "active pin changed during renew",
                })),
            )?;
            return Err(LocusError::msg(
                "active pin changed during renew (concurrent leave or enter); renew aborted \
                 and its new generation revoked. Check `locus whoami`; re-pin with \
                 `locus enter <alias>` if needed",
            ));
        }
        self.write_session_file(path, renewed)
    }

    // ── Bindings ──────────────────────────────────────────────────────────

    pub fn save_binding(&self, binding: &Binding) -> Result<PathBuf> {
        self.write_binding(binding, true).map(|(path, _)| path)
    }

    /// [`Store::save_binding`] that refuses, under the bindings lock, to
    /// replace an existing binding unless `replace` is set, so a check made
    /// before the write cannot be raced by another writer. Also reports
    /// whether the file was written, determined while holding the lock.
    pub fn create_binding_with_outcome(
        &self,
        binding: &Binding,
        replace: bool,
    ) -> Result<(PathBuf, bool)> {
        self.write_binding(binding, replace)
    }

    /// Check for an equivalent existing binding without following symlinks.
    /// Normal reads hold the bindings lock; preview snapshots never create it.
    pub fn binding_matches(&self, binding: &Binding) -> Result<bool> {
        let _lock = self.lock_bindings_for_read()?;
        let path = self.bindings_dir().join(format!("{}.toml", binding.alias));
        ensure_under_dir(&self.bindings_dir(), &path)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            return Ok(false);
        }
        let raw =
            fs::read_to_string(&path).map_err(|e| binding_unreadable_error(&binding.alias, &e))?;
        let existing = parse_binding_safely(&raw, &binding.alias)?;
        Ok(existing.to_toml()? == binding.to_toml()?)
    }

    fn write_binding(&self, binding: &Binding, replace: bool) -> Result<(PathBuf, bool)> {
        self.require_local_control("save binding")?;
        binding.validate()?;
        // Double-check alias cannot escape bindings/ (also enforced in validate)
        validate_name_component("alias", &binding.alias)?;
        // Reserved prefix: the MCP gate never routes `locus*__tool` names
        // (session::split_namespaced_tool), so a `locus*` alias would be
        // silently unreachable from agents. Fail closed at create/import;
        // legacy hand-written files are flagged by doctor (`reserved_alias`).
        if binding.alias.starts_with("locus") {
            return Err(LocusError::msg(format!(
                "alias '{}' is reserved: aliases starting with 'locus' collide with the control-tool \
                 namespace and cannot be routed through the MCP gate — choose a different alias",
                binding.alias
            )));
        }
        let _lock = crate::credential_migration::lock_bindings(self)?;
        let path = self.bindings_dir().join(format!("{}.toml", binding.alias));
        ensure_under_dir(&self.bindings_dir(), &path)?;
        // Refuse an existing binding link even when replacement is requested.
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(LocusError::msg(format!(
                    "binding '{}' is a symlink ({}); refusing to write through it because the \
                     write would land in the link's target — remove the link (`rm {}`), then \
                     re-run the command",
                    binding.alias,
                    path.display(),
                    path.display()
                )));
            }
            Ok(_) if !replace => {
                let existing = fs::read_to_string(&path)
                    .map_err(|e| binding_unreadable_error(&binding.alias, &e))?;
                let existing = parse_binding_safely(&existing, &binding.alias)?;
                if existing.to_toml()? == binding.to_toml()? {
                    return Ok((path, false));
                }
                return Err(LocusError::msg(format!(
                    "binding '{alias}' already exists; nothing written — inspect it with \
                     `locus binding show {alias}`, replace it with `locus binding add {alias} --force`, \
                     or choose another alias",
                    alias = binding.alias
                )));
            }
            _ => {}
        }
        crate::fs_atomic::write_private(&path, binding.to_toml()?.as_bytes())?;
        self.audit("binding.save", &binding.alias, None)?;
        Ok((path, true))
    }

    pub fn load_binding(&self, alias_or_id: &str) -> Result<Binding> {
        // Reject path traversal before any filesystem join
        if alias_or_id.contains('/')
            || alias_or_id.contains('\\')
            || alias_or_id.contains("..")
            || alias_or_id.contains('\0')
        {
            return Err(LocusError::msg(format!(
                "invalid binding name '{alias_or_id}': path separators and '..' are not allowed; use the alias shown by `locus binding list`"
            )));
        }
        // Prefer alias filename (alias charset validated on save; still constrain join)
        let bindings_lock = self.lock_bindings_for_read()?;
        let by_alias = self.bindings_dir().join(format!("{alias_or_id}.toml"));
        // `ensure_under_dir`'s canonicalize is the existence probe; a separate
        // `exists()` stat only duplicated it. The symlink check still runs
        // before the open so an out-of-store link is refused, never read.
        ensure_under_dir(&self.bindings_dir(), &by_alias)?;
        match fs::read_to_string(&by_alias) {
            Ok(raw) => {
                let binding = parse_binding_safely(&raw, alias_or_id)?;
                validate_loaded_binding(&binding, alias_or_id)?;
                return Ok(binding);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(binding_unreadable_error(alias_or_id, &e)),
        }
        drop(bindings_lock);
        // Scan for id match
        for b in self.list_bindings()? {
            if b.id == alias_or_id || b.alias == alias_or_id {
                return self.load_binding(&b.alias);
            }
        }
        Err(LocusError::BindingNotFound(alias_or_id.into()))
    }

    pub fn list_bindings(&self) -> Result<Vec<BindingSummary>> {
        Ok(self
            .load_bindings()?
            .iter()
            .map(BindingSummary::from)
            .collect())
    }

    /// Every binding, sorted by file name, read and parsed once under one
    /// bindings lock. Fails closed on the first unreadable or invalid file.
    pub fn load_bindings(&self) -> Result<Vec<Binding>> {
        let _lock = self.lock_bindings_for_read()?;
        let mut out = Vec::new();
        let dir = self.bindings_dir();
        for (path, raw) in crate::fs_scan::list_files_text(&dir, "toml")? {
            let label = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| validate_name_component("alias", s).is_ok())
                .unwrap_or("unknown");
            let raw = raw.map_err(|e| binding_unreadable_error(label, &e))?;
            let binding = parse_binding_safely(&raw, label)?;
            validate_loaded_binding(&binding, label)?;
            out.push(binding);
        }
        Ok(out)
    }

    pub(crate) fn lock_bindings_for_read(&self) -> Result<Option<fs::File>> {
        if self.existing_only {
            // Advisory previews may race the first lock's creation. Apply
            // revalidates under its normal creating lock before any mutation.
            crate::credential_migration::lock_bindings_existing(self)
        } else {
            crate::credential_migration::lock_bindings(self).map(Some)
        }
    }

    /// Explicitly convert conservative legacy bare Phantom names to `phm:NAME`.
    /// Dry-run is the default; unsafe values require manual editing and are never echoed.
    pub fn migrate_legacy_credential_refs(
        &self,
        alias: &str,
        write: bool,
    ) -> Result<CredentialRefMigration> {
        if write {
            self.require_local_control("migrate binding credential references")?;
        }
        crate::credential_migration::migrate(self, alias, write)
    }

    pub fn remove_binding(&self, alias: &str) -> Result<()> {
        self.require_local_control("remove binding")?;
        validate_name_component("alias", alias)?;
        let _lock = crate::credential_migration::lock_bindings(self)?;
        let path = self.bindings_dir().join(format!("{alias}.toml"));
        ensure_under_dir(&self.bindings_dir(), &path)?;
        if !path.exists() {
            return Err(LocusError::BindingNotFound(alias.into()));
        }
        fs::remove_file(path)?;
        self.audit("binding.remove", alias, None)?;
        Ok(())
    }

    // ── Workspace templates (graph share surface) ─────────────────────────

    /// Persist a named workspace template under `$LOCUS_HOME/workspaces/`.
    pub fn save_workspace_template(&self, name: &str, cfg: &WorkspaceConfig) -> Result<PathBuf> {
        self.require_local_control("save workspace template")?;
        validate_name_component("workspace name", name)?;
        fs::create_dir_all(self.workspaces_dir())?;
        let path = self.workspaces_dir().join(format!("{name}.toml"));
        ensure_under_dir(&self.workspaces_dir(), &path)?;
        crate::fs_atomic::write_private(&path, cfg.to_toml()?.as_bytes())?;
        Ok(path)
    }

    /// List workspace templates as `(name, config)`.
    pub fn list_workspace_templates(&self) -> Result<Vec<WorkspaceTemplate>> {
        let mut out = Vec::new();
        let dir = self.workspaces_dir();
        for (path, raw) in crate::fs_scan::list_files_text(&dir, "toml")? {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if name.is_empty() {
                continue;
            }
            match WorkspaceConfig::parse(&raw?) {
                Ok(config) => out.push(WorkspaceTemplate { name, config }),
                Err(_) => continue,
            }
        }
        Ok(out)
    }

    // ── Binding graph export / import ─────────────────────────────────────

    /// List the shareable local graph surface (bindings + workspace templates).
    pub fn graph_list(&self) -> Result<Vec<GraphListEntry>> {
        let mut out = Vec::new();
        for summary in self.list_bindings()? {
            let binding = self.load_binding(&summary.alias)?;
            out.push(GraphListEntry {
                kind: "binding".into(),
                name: binding.alias.clone(),
                tenant: Some(binding.tenant.clone()),
                description: binding.description.clone(),
                providers: binding
                    .providers
                    .iter()
                    .map(|p| p.provider.clone())
                    .collect(),
                credentials: binding
                    .providers
                    .iter()
                    .map(|p| crate::credential::credential_metadata(&p.credential_ref))
                    .collect(),
                default_binding: None,
                allowed_bindings: Vec::new(),
            });
        }
        for ws in self.list_workspace_templates()? {
            out.push(GraphListEntry {
                kind: "workspace".into(),
                name: ws.name,
                tenant: None,
                description: None,
                providers: Vec::new(),
                credentials: Vec::new(),
                default_binding: ws.config.default_binding,
                allowed_bindings: ws.config.allowed_bindings,
            });
        }
        Ok(out)
    }

    /// Export selected (or all) bindings + workspace templates to an encrypted `.locusgraph` file.
    ///
    /// Only CredentialRefs are written — never resolved secret values.
    pub fn graph_export(
        &self,
        aliases: Option<&[String]>,
        out: &Path,
        passphrase: &str,
    ) -> Result<GraphExportResult> {
        self.require_local_control("export binding graph")?;
        let (bindings, workspaces) = self.graph_export_selection(aliases)?;
        let meta = GraphMeta {
            source_host: source_host(),
            locus_version: Some(crate::VERSION.into()),
        };
        let envelope = GraphEnvelope::build(bindings, workspaces, meta)?;
        let plain = envelope.to_json_bytes()?;
        let encrypted = encrypt_graph(&plain, passphrase)?;

        let write = || -> std::io::Result<()> {
            if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            fs::write(out, &encrypted)
        };
        write().map_err(|e| {
            let why = if out.is_dir() {
                "that path is a directory, not a file".to_string()
            } else {
                e.to_string()
            };
            LocusError::msg(format!(
                "cannot write graph file {}: {why} — nothing was exported; choose a file path in a directory you can write to, then re-run `locus graph export --out <file>`",
                out.display()
            ))
        })?;

        let binding_aliases: Vec<String> =
            envelope.bindings.iter().map(|b| b.alias.clone()).collect();
        let workspace_names: Vec<String> =
            envelope.workspaces.iter().map(|w| w.name.clone()).collect();

        self.audit(
            "graph.export",
            binding_aliases.first().map(|s| s.as_str()).unwrap_or("-"),
            Some(serde_json::json!({
                "path": out.display().to_string(),
                "bindings": binding_aliases,
                "workspaces": workspace_names,
                "exported_at": envelope.exported_at,
            })),
        )?;

        Ok(GraphExportResult {
            path: out.display().to_string(),
            binding_aliases,
            workspace_names,
            exported_at: envelope.exported_at,
        })
    }

    /// The bindings and workspace templates [`Store::graph_export`] would
    /// include. Read-only (`locus graph export --dry-run`).
    pub fn graph_export_selection(
        &self,
        aliases: Option<&[String]>,
    ) -> Result<(Vec<Binding>, Vec<WorkspaceTemplate>)> {
        let summaries = self.list_bindings()?;
        let wanted: Vec<String> = match aliases {
            None | Some([]) => summaries.iter().map(|s| s.alias.clone()).collect(),
            Some(list) => list.to_vec(),
        };

        let mut bindings = Vec::new();
        for alias in &wanted {
            let b = self.load_binding(alias)?;
            bindings.push(b);
        }
        if bindings.is_empty() {
            return Err(LocusError::msg(
                "no bindings to export: this store has no bindings yet — add one with \
                 `locus binding add <alias>` (or `locus init --with-samples`), then re-run `locus graph export`",
            ));
        }

        // Include workspace templates that reference any exported alias (or all if exporting everything)
        let export_all = aliases.map(|a| a.is_empty()).unwrap_or(true) || aliases.is_none();
        let exported_aliases: std::collections::BTreeSet<_> =
            bindings.iter().map(|b| b.alias.as_str()).collect();
        let mut workspaces = Vec::new();
        for ws in self.list_workspace_templates()? {
            let include = export_all
                || ws
                    .config
                    .default_binding
                    .as_deref()
                    .is_some_and(|d| exported_aliases.contains(d))
                || ws
                    .config
                    .allowed_bindings
                    .iter()
                    .any(|a| exported_aliases.contains(a.as_str()))
                || exported_aliases.contains(ws.name.as_str());
            if include {
                workspaces.push(ws);
            }
        }

        Ok((bindings, workspaces))
    }

    /// Import an encrypted `.locusgraph` file: validate + `save_binding` each entry.
    ///
    /// Without `force`, existing bindings / workspace templates are skipped (reported).
    /// With `force`, they are overwritten.
    pub fn graph_import(
        &self,
        path: &Path,
        passphrase: &str,
        force: bool,
    ) -> Result<GraphImportResult> {
        self.require_local_control("import binding graph")?;
        self.graph_import_with(path, passphrase, force, true)
    }

    /// What [`Store::graph_import`] would import or skip, without writing or
    /// the control gate (`locus graph import --dry-run`). Still decrypts, so
    /// a wrong passphrase or corrupt file fails exactly like the real import.
    pub fn graph_import_preview(
        &self,
        path: &Path,
        passphrase: &str,
        force: bool,
    ) -> Result<GraphImportResult> {
        self.graph_import_with(path, passphrase, force, false)
    }

    fn graph_import_with(
        &self,
        path: &Path,
        passphrase: &str,
        force: bool,
        write: bool,
    ) -> Result<GraphImportResult> {
        let file_bytes = fs::read(path).map_err(|e| {
            LocusError::msg(format!(
                "cannot read graph file {}: {e} — pass the path of a file written by \
                     `locus graph export --out <file>`",
                path.display()
            ))
        })?;
        let plain = decrypt_graph(&file_bytes, passphrase)?;
        let envelope = GraphEnvelope::from_json_bytes(&plain)?;

        let mut bindings_imported = Vec::new();
        let mut bindings_skipped = Vec::new();
        for body in &envelope.bindings {
            let binding = Binding::from_body(body.clone());
            binding.validate()?;
            let exists = self
                .bindings_dir()
                .join(format!("{}.toml", binding.alias))
                .exists();
            if exists && !force {
                bindings_skipped.push(binding.alias.clone());
                continue;
            }
            if write {
                // save_binding audits binding.save — also track graph.import at end
                self.save_binding(&binding)?;
            }
            bindings_imported.push(binding.alias.clone());
        }

        let mut workspaces_imported = Vec::new();
        let mut workspaces_skipped = Vec::new();
        for ws in &envelope.workspaces {
            validate_name_component("workspace name", &ws.name)?;
            let exists = self
                .workspaces_dir()
                .join(format!("{}.toml", ws.name))
                .exists();
            if exists && !force {
                workspaces_skipped.push(ws.name.clone());
                continue;
            }
            if write {
                self.save_workspace_template(&ws.name, &ws.config)?;
            }
            workspaces_imported.push(ws.name.clone());
        }

        if write {
            self.audit(
                "graph.import",
                bindings_imported
                    .first()
                    .or(bindings_skipped.first())
                    .map(|s| s.as_str())
                    .unwrap_or("-"),
                Some(serde_json::json!({
                    "path": path.display().to_string(),
                    "bindings_imported": bindings_imported,
                    "bindings_skipped": bindings_skipped,
                    "workspaces_imported": workspaces_imported,
                    "workspaces_skipped": workspaces_skipped,
                    "force": force,
                    "source_exported_at": envelope.exported_at,
                })),
            )?;
        }

        Ok(GraphImportResult {
            bindings_imported,
            bindings_skipped,
            workspaces_imported,
            workspaces_skipped,
            source_host: envelope.meta.source_host,
            exported_at: Some(envelope.exported_at),
        })
    }

    // ── Sessions ──────────────────────────────────────────────────────────

    pub fn pin(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        client: Option<String>,
        force: bool,
    ) -> Result<Session> {
        self.pin_with_ttl(alias_or_id, cwd, client, force, None)
    }

    /// [`Store::pin`] with an explicit auto-leave TTL request (`locus enter
    /// --ttl`). The request is capped by the binding's `policy.max_ttl` —
    /// never extended (fail closed).
    pub fn pin_with_ttl(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        client: Option<String>,
        force: bool,
        ttl: Option<Duration>,
    ) -> Result<Session> {
        self.pin_with_opts(alias_or_id, cwd, client, force, None, true, ttl)
    }

    /// Experimental namespaced multi-binding pin, with an explicit auto-leave
    /// TTL request capped by the primary binding's `policy.max_ttl`.
    ///
    /// `aliases` must contain at least two distinct binding aliases. Tools are
    /// exposed as `alias__toolname` in locus-mcp. Primary (first) alias owns
    /// whoami tenant display and seal binding_id.
    pub fn pin_namespaced_with_ttl(
        &self,
        aliases: &[String],
        cwd: &Path,
        client: Option<String>,
        force: bool,
        ttl: Option<Duration>,
    ) -> Result<Session> {
        if aliases.len() < 2 {
            return Err(LocusError::msg(
                "namespaced pin requires at least two bindings (e.g. `locus pin --ns a,b`)",
            ));
        }
        let mut seen = Vec::new();
        for a in aliases {
            let t = a.trim();
            if t.is_empty() {
                continue;
            }
            if !seen.iter().any(|x: &String| x == t) {
                seen.push(t.to_string());
            }
        }
        if seen.len() < 2 {
            return Err(LocusError::msg(
                "namespaced pin requires at least two distinct bindings: pass them as `--ns <alias1>,<alias2>` (list aliases with `locus binding list`), or pin one with `locus enter <alias>`",
            ));
        }
        let primary = seen[0].clone();
        let rest = seen[1..].to_vec();
        self.pin_with_opts(&primary, cwd, client, force, Some(rest), true, ttl)
    }

    /// Create a session for `locus run` — sealed temporary pin that does **not**
    /// overwrite `active.json` unless `share_pin` is true.
    ///
    /// Session file is written to `sessions/run-<suffix>.json` (caller supplies
    /// a unique suffix, typically process pid).
    pub fn create_run_session(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        client: Option<String>,
        force: bool,
        share_pin: bool,
        run_suffix: &str,
    ) -> Result<(Session, PathBuf)> {
        let run_path = self.run_session_path(run_suffix);
        let backing_type = if share_pin {
            SessionBackingType::Active
        } else {
            SessionBackingType::Run
        };
        let backing_path = if share_pin {
            self.active_session_path()
        } else {
            run_path.clone()
        };
        let session = self.pin_with_opts_source(
            alias_or_id,
            cwd,
            client.or_else(|| Some("run".into())),
            force,
            None,
            share_pin,
            backing_type,
            Some(backing_path.clone()),
            Some(PinSource::Run),
            None,
            SessionAuthority::LocalControl,
        )?;
        // When share_pin is false, pin_with_opts still built the session but did
        // not write active.json — write run session file.
        if !share_pin {
            self.write_session_file(&run_path, &session)?;
        }
        self.audit(
            "session.run",
            &session.binding_alias,
            Some(serde_json::json!({
                "session_id": session.session_id,
                "share_pin": share_pin,
                "run_path": run_path.display().to_string(),
            })),
        )?;
        Ok((session, backing_path))
    }

    pub fn run_session_path(&self, suffix: &str) -> PathBuf {
        self.sessions_dir()
            .join(format!("run-{}.json", sanitize_session_suffix(suffix)))
    }

    /// Remove a temporary run session file (best-effort worker cleanup).
    pub fn cleanup_run_session(&self, path: &Path, session: &Session) -> Result<()> {
        self.cleanup_named_session(path, session, "run-")
    }

    /// Create a CI / ephemeral sealed session under `sessions/ci-<id>.json`.
    ///
    /// Does **not** touch `active.json`. Workspace allowlist is enforced unless
    /// `force`. TTL is capped by the binding's `policy.max_ttl` when set.
    ///
    /// Audit op: `ci.mint`.
    pub fn create_ci_session(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        force: bool,
        ttl: Option<Duration>,
    ) -> Result<(Session, PathBuf)> {
        let session = self.pin_with_opts_source(
            alias_or_id,
            cwd,
            Some("ci".into()),
            force,
            None,
            false, // never write active.json
            SessionBackingType::Ci,
            None,
            Some(PinSource::Ci),
            ttl,
            SessionAuthority::Delegated,
        )?;
        // Prefer session_id tail as file suffix so LOCUS_SESSION_ID can find it.
        let suffix = session
            .session_id
            .strip_prefix("ses_")
            .unwrap_or(&session.session_id);
        let ci_path = self.ci_session_path(suffix);
        self.write_session_file(&ci_path, &session)?;
        self.audit(
            "ci.mint",
            &session.binding_alias,
            Some(serde_json::json!({
                "session_id": session.session_id,
                "expires_at": session.expires_at.to_rfc3339(),
                "path": ci_path.display().to_string(),
            })),
        )?;
        Ok((session, ci_path))
    }

    pub fn ci_session_path(&self, suffix: &str) -> PathBuf {
        self.sessions_dir()
            .join(format!("ci-{}.json", sanitize_session_suffix(suffix)))
    }

    /// Remove a temporary CI session file (best-effort worker cleanup).
    pub fn cleanup_ci_session(&self, path: &Path, session: &Session) -> Result<()> {
        self.cleanup_named_session(path, session, "ci-")
    }

    /// Best-effort worker-home removal, hardened against traversal and
    /// symlink escape: the recorded path must *canonicalize* to a location
    /// strictly under this store's `workers/` root or it is left untouched
    /// (fail closed — a forged `worker_home` with `..` components or a
    /// symlink pointing outside the store must never be followed into a
    /// recursive delete). Removal failures are swallowed: cleanup is
    /// best-effort and must never block a teardown.
    pub(crate) fn remove_worker_home_if_safe(&self, worker_home: &str) {
        let wh = PathBuf::from(worker_home);
        if !wh.exists() {
            return;
        }
        let Ok(workers_root) = self.workers_dir().canonicalize() else {
            return;
        };
        let Ok(canonical) = wh.canonicalize() else {
            return;
        };
        // Strictly under the root: never the root itself, never a sibling
        // that merely shares a textual prefix (component-wise comparison).
        if canonical != workers_root && canonical.starts_with(&workers_root) {
            let _ = fs::remove_dir_all(&canonical);
        }
    }

    fn cleanup_named_session(&self, path: &Path, session: &Session, prefix: &str) -> Result<()> {
        self.revoke_session_authority(session)?;
        self.remove_worker_home_if_safe(&session.worker_home);
        if path.exists()
            && path.starts_with(self.sessions_dir())
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix))
        {
            let _ = fs::remove_file(path);
        }
        Ok(())
    }

    // ── MCP multi-tenant grants ──────────────────────────────────────────

    /// Directory holding MCP multi-tenant grant records
    /// (`mcp-grants/<grant_id>.json`, 0600 — token HMAC only, never secrets).
    pub fn mcp_grants_dir(&self) -> PathBuf {
        self.home.join("mcp-grants")
    }

    fn mcp_grant_path(&self, grant_id: &str) -> Option<PathBuf> {
        if !is_safe_mcp_grant_id(grant_id) {
            return None;
        }
        Some(self.mcp_grants_dir().join(format!("{grant_id}.json")))
    }

    fn mcp_grant_token_material(grant_id: &str, secret: &str) -> String {
        format!("mcp-grant:{grant_id}:{secret}")
    }

    /// Mint a multi-tenant MCP grant: a sealed delegated CI-backed session
    /// (never touches `active.json`) plus an opaque bearer token
    /// `lmt_<grant_id>.<secret>`. Only the seal-key HMAC of the token is
    /// stored at rest; the returned token is printed exactly once by the CLI.
    ///
    /// Audit op: `mcp.grant_mint` (grant_id / session_id / alias / expiry only).
    pub fn create_mcp_grant(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        ttl: Option<Duration>,
        label: Option<String>,
        force: bool,
    ) -> Result<(Session, McpGrant, String)> {
        let (session, _ci_path) = self.create_ci_session(alias_or_id, cwd, force, ttl)?;
        let grant_id = crate::seal::random_hex(8);
        let secret = crate::seal::random_hex(32);
        let token = format!("lmt_{grant_id}.{secret}");
        let token_seal = self
            .seal_key()?
            .seal(&Self::mcp_grant_token_material(&grant_id, &secret));
        let grant = McpGrant {
            v: 1,
            grant_id: grant_id.clone(),
            token_seal,
            session_id: session.session_id.clone(),
            binding_alias: session.binding_alias.clone(),
            tenant: session.tenant.clone(),
            created_at: crate::time::now_rfc3339(),
            expires_at: session.expires_at,
            label,
            revoked: false,
        };
        fs::create_dir_all(self.mcp_grants_dir())?;
        let path = self.mcp_grant_path(&grant_id).ok_or_else(|| {
            LocusError::msg("invalid grant id: list grants with `locus mcp list`")
        })?;
        // Fail closed on grant_id collision: never overwrite an existing
        // grant record (create_new / O_EXCL semantics).
        crate::fs_atomic::write_private_new(
            &path,
            serde_json::to_string_pretty(&grant)?.as_bytes(),
        )
        .map_err(|e| {
            LocusError::msg(format!(
                "refusing to mint MCP grant `{grant_id}`: {e} (existing grant file is never overwritten)"
            ))
        })?;
        self.audit(
            "mcp.grant_mint",
            &grant.binding_alias,
            Some(serde_json::json!({
                "grant_id": grant.grant_id,
                "session_id": grant.session_id,
                "tenant": grant.tenant,
                "expires_at": grant.expires_at.to_rfc3339(),
                "label": grant.label,
            })),
        )?;
        Ok((session, grant, token))
    }

    /// Load a grant record by public grant id. Corrupt / mismatched files
    /// read as unknown (fail closed).
    pub fn load_mcp_grant(&self, grant_id: &str) -> Result<Option<McpGrant>> {
        let Some(path) = self.mcp_grant_path(grant_id) else {
            return Ok(None);
        };
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let grant: McpGrant = match serde_json::from_str(&raw) {
            Ok(g) => g,
            Err(_) => return Ok(None),
        };
        if grant.v != 1 || grant.grant_id != grant_id {
            return Ok(None);
        }
        Ok(Some(grant))
    }

    /// All grant records (operator surface: `locus mcp list`, doctor).
    pub fn list_mcp_grants(&self) -> Result<Vec<McpGrant>> {
        let dir = self.mcp_grants_dir();
        let mut out = Vec::new();
        for path in crate::fs_scan::list_files(&dir, "json")? {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !is_safe_mcp_grant_id(stem) {
                continue;
            }
            if let Some(grant) = self.load_mcp_grant(stem)? {
                out.push(grant);
            }
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        Ok(out)
    }

    /// Verify an opaque tenant bearer token `lmt_<grant_id>.<secret>`.
    ///
    /// Uniform `Invalid` on parse failure, unknown grant, MAC mismatch, or
    /// revocation — never reveals which check failed. `Expired` is only
    /// returned AFTER the HMAC proved possession of the secret (safe to hint
    /// a re-mint to the legitimate holder).
    pub fn verify_mcp_grant_token(
        &self,
        token: &str,
    ) -> std::result::Result<McpGrant, McpGrantAuthError> {
        let Some((grant_id, secret)) = parse_mcp_grant_token(token) else {
            return Err(McpGrantAuthError::Invalid {
                grant_id: None,
                grant_dead: false,
            });
        };
        let invalid = |grant_dead: bool| McpGrantAuthError::Invalid {
            grant_id: Some(grant_id.to_string()),
            grant_dead,
        };
        let grant = match self.load_mcp_grant(grant_id) {
            Ok(Some(g)) => g,
            // Missing / corrupt record: definitively dead (revoke deletes the
            // file) — safe for the server to sweep this grant's sessions.
            Ok(None) => return Err(invalid(true)),
            // Transient IO error: fail closed but do NOT declare death.
            Err(_) => return Err(invalid(false)),
        };
        let Ok(key) = self.seal_key() else {
            return Err(invalid(false));
        };
        // Constant-time MAC compare (SealKey::verify).
        if !key.verify(
            &Self::mcp_grant_token_material(grant_id, secret),
            &grant.token_seal,
        ) {
            return Err(invalid(false));
        }
        if grant.revoked {
            // MAC proved possession; the grant is definitively revoked.
            return Err(invalid(true));
        }
        if grant.is_expired() {
            return Err(McpGrantAuthError::Expired {
                grant: Box::new(grant),
            });
        }
        Ok(grant)
    }

    /// Revoke a grant: mark + delete the grant file, then tear down the
    /// backing sealed session (authority revoke + session file + hardened
    /// worker-home removal via [`Store::cleanup_ci_session`]).
    ///
    /// Audit op: `mcp.grant_revoke`.
    pub fn revoke_mcp_grant(&self, grant_id: &str) -> Result<Option<McpGrant>> {
        let Some(grant) = self.load_mcp_grant(grant_id)? else {
            return Ok(None);
        };
        let mut revoked = grant.clone();
        revoked.revoked = true;
        if let Some(path) = self.mcp_grant_path(grant_id) {
            // Mark revoked first so a crash between steps still fails closed,
            // then delete the record.
            let _ = crate::fs_atomic::write_private(
                &path,
                serde_json::to_string_pretty(&revoked)?.as_bytes(),
            );
            let _ = fs::remove_file(&path);
        }
        if let Ok(Some(resolved)) = self.load_session_by_id_resolved(&grant.session_id) {
            let _ = self.cleanup_ci_session(&resolved.path, &resolved.session);
        }
        self.audit(
            "mcp.grant_revoke",
            &grant.binding_alias,
            Some(serde_json::json!({
                "grant_id": grant.grant_id,
                "session_id": grant.session_id,
            })),
        )?;
        Ok(Some(revoked))
    }

    pub fn load_session_by_id_resolved(&self, session_id: &str) -> Result<Option<ResolvedSession>> {
        let Some(path) = self.session_path_by_id(session_id)? else {
            return Ok(None);
        };
        let backing_type = self.backing_type_for_path(&path)?;
        let resolved = self.read_session_resolved(&path, backing_type)?;
        Ok((resolved.session.session_id == session_id).then_some(resolved))
    }

    fn session_path_by_id(&self, session_id: &str) -> Result<Option<PathBuf>> {
        if session_id.is_empty()
            || session_id.contains('/')
            || session_id.contains('\\')
            || session_id.contains("..")
            || session_id.contains('\0')
        {
            return Ok(None);
        }
        let dir = self.sessions_dir();
        if !dir.exists() {
            return Ok(None);
        }
        // Fast path: ci-<id without ses_>
        if let Some(tail) = session_id.strip_prefix("ses_") {
            let ci = self.ci_session_path(tail);
            if ci.exists() {
                // Same checks, and the same named-file errors, as every other
                // session read; the id comparison below is the only difference.
                let s = self
                    .read_session_resolved(&ci, SessionBackingType::Ci)?
                    .session;
                if s.session_id == session_id {
                    return Ok(Some(ci));
                }
            }
        }
        // active.json
        if let Some(s) = self.read_active_session_file()? {
            if s.session_id == session_id {
                return Ok(Some(self.active_session_path()));
            }
        }
        // Scan remaining session files
        for (path, raw) in crate::fs_scan::list_files_text(&dir, "json")? {
            let Ok(raw) = raw else { continue };
            if let Ok(s) = serde_json::from_str::<Session>(&raw) {
                if s.session_id == session_id {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    }

    /// Internal pin builder. When `write_active` is false, builds a sealed
    /// session + worker home but leaves `active.json` untouched.
    #[allow(clippy::too_many_arguments)]
    fn pin_with_opts(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        client: Option<String>,
        force: bool,
        extra_namespaces: Option<Vec<String>>,
        write_active: bool,
        ttl_override: Option<Duration>,
    ) -> Result<Session> {
        self.pin_with_opts_source(
            alias_or_id,
            cwd,
            client,
            force,
            extra_namespaces,
            write_active,
            SessionBackingType::Active,
            Some(self.active_session_path()),
            None,
            ttl_override,
            SessionAuthority::LocalControl,
        )
    }

    /// Read-only half of every pin: load the binding (and namespaces), apply
    /// the workspace allowlist, and resolve the effective TTL. No control
    /// gate, no write. `locus pin/enter/switch --dry-run` previews through
    /// this exact path, so a plan and the real pin cannot disagree on target,
    /// allowlist or TTL.
    pub fn resolve_pin(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        force: bool,
        extra_namespaces: Option<Vec<String>>,
        ttl_override: Option<Duration>,
    ) -> Result<PinResolution> {
        let binding = self.load_binding(alias_or_id)?;
        let ws = find_workspace(cwd)?;
        let mut workspace_override = false;

        if let Some((ref policy, ref cfg)) = ws {
            if !cfg.allows(&binding.alias) && !cfg.allows(&binding.id) {
                if !force {
                    return Err(LocusError::binding_not_allowed(
                        &binding.alias,
                        policy,
                        &cfg.allowed_bindings,
                    ));
                }
                workspace_override = true;
            }
        }

        // Validate + fingerprint extra namespaces (namespaced mode).
        let mut ns_aliases = Vec::new();
        let mut ns_fps = Vec::new();
        if let Some(extra) = extra_namespaces {
            for alias in extra {
                let b = self.load_binding(&alias)?;
                if let Some((ref policy, ref cfg)) = ws {
                    if !cfg.allows(&b.alias) && !cfg.allows(&b.id) {
                        if !force {
                            return Err(LocusError::binding_not_allowed(
                                &b.alias,
                                policy,
                                &cfg.allowed_bindings,
                            ));
                        }
                        workspace_override = true;
                    }
                }
                if b.alias == binding.alias {
                    continue;
                }
                ns_aliases.push(b.alias.clone());
                ns_fps.push(binding_fingerprint(&b));
            }
        }

        let max_ttl = binding
            .policy
            .max_ttl
            .as_deref()
            .map(parse_ttl)
            .transpose()?
            .unwrap_or_else(|| Duration::hours(8));
        let default_ttl = binding
            .policy
            .default_ttl
            .as_deref()
            .map(parse_ttl)
            .transpose()?;
        // Precedence: explicit request (--ttl / CI mint) > binding
        // policy.default_ttl > policy.max_ttl. The winner is always capped by
        // max_ttl (fail closed on over-long pins).
        let (requested, ttl_source) = match (ttl_override, default_ttl) {
            (Some(req), _) => (Some(req), "flag"),
            (None, Some(d)) => (Some(d), "binding_default"),
            (None, None) => (None, "max_ttl"),
        };
        let ttl = match requested {
            Some(req) if req <= max_ttl => req,
            _ => max_ttl,
        };
        Ok(PinResolution {
            binding,
            namespaces: ns_aliases,
            namespace_fps: ns_fps,
            workspace: ws,
            ttl,
            ttl_source,
            workspace_override,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn pin_with_opts_source(
        &self,
        alias_or_id: &str,
        cwd: &Path,
        client: Option<String>,
        force: bool,
        extra_namespaces: Option<Vec<String>>,
        write_active: bool,
        backing_type: SessionBackingType,
        backing_path: Option<PathBuf>,
        source_override: Option<PinSource>,
        ttl_override: Option<Duration>,
        authority: SessionAuthority,
    ) -> Result<Session> {
        let replaced_stale = if write_active && backing_type == SessionBackingType::Active {
            self.require_local_control_to_replace_active("mint or replace session")?
        } else {
            self.require_local_control("mint or replace session")?;
            None
        };
        let PinResolution {
            binding,
            namespaces: ns_aliases,
            namespace_fps: ns_fps,
            workspace: ws,
            ttl,
            ttl_source,
            workspace_override,
        } = self.resolve_pin(alias_or_id, cwd, force, extra_namespaces, ttl_override)?;
        let source = if let Some(src) = source_override {
            src
        } else if client.as_deref() == Some("run") {
            PinSource::Run
        } else if client.as_deref() == Some("ci") {
            PinSource::Ci
        } else if let Some((ref path, ref cfg)) = ws {
            if cfg.default_binding.as_deref() == Some(binding.alias.as_str())
                || cfg.default_binding.as_deref() == Some(binding.id.as_str())
            {
                PinSource::Dir {
                    path: path.display().to_string(),
                }
            } else {
                PinSource::Explicit
            }
        } else {
            PinSource::Explicit
        };

        // Gate passed and target resolved: start the history entry's git
        // lookup now so it runs alongside the session and audit writes.
        let pending_history = write_active
            .then(|| crate::pin_history::begin_pin(&self.home, cwd))
            .flatten();
        let key = self.seal_key()?;
        let worker_home = self
            .workers_dir()
            .join(format!("pending-{}", binding.alias));
        let mut session = Session::new_with_authority(
            &binding.id,
            &binding.alias,
            &binding.tenant,
            binding.principal.clone(),
            source,
            authority,
            client,
            ttl,
            worker_home.display().to_string(),
            &key,
        );
        let worker_home = self.workers_dir().join(&session.session_id);
        fs::create_dir_all(&worker_home)?;
        fs::create_dir_all(worker_home.join("gh"))?;
        fs::create_dir_all(worker_home.join("aws"))?;
        session.worker_home = worker_home.display().to_string();
        session.binding_fp = Some(binding_fingerprint(&binding));

        if !ns_aliases.is_empty() {
            session.mode = SessionMode::Namespaced;
            session.namespaces = ns_aliases;
            session.namespace_fps = ns_fps;
        }
        let backing_path = match backing_path {
            Some(path) => path,
            None if backing_type == SessionBackingType::Ci => {
                let suffix = session
                    .session_id
                    .strip_prefix("ses_")
                    .unwrap_or(&session.session_id);
                self.ci_session_path(suffix)
            }
            None => return Err(LocusError::InvalidSeal),
        };
        let canonical_backing = self.canonical_session_path(&backing_path)?;
        session.set_backing(backing_type, &canonical_backing)?;
        session.authority_anchor = Some(self.issue_session_authority(&session)?);
        session.reseal(&key);

        if write_active {
            let path = self.active_session_path();
            // Audit the stale replacement BEFORE overwriting active.json: if
            // the audit write fails, the dead pin stays as it was (no
            // unaudited replacement, no half state).
            if let Some((old_id, reason)) = replaced_stale {
                self.audit(
                    "session.replace_stale",
                    &binding.alias,
                    Some(serde_json::json!({
                        "replaced_session_id": old_id,
                        "session_id": session.session_id,
                        "reason": reason,
                    })),
                )?;
            }
            self.write_session_file(&path, &session)?;
            let mut detail = serde_json::json!({
                "session_id": session.session_id,
                "tenant": session.tenant,
                "cwd": cwd.display().to_string(),
                "mode": match session.mode {
                    SessionMode::Exclusive => "exclusive",
                    SessionMode::Namespaced => "namespaced",
                },
                "namespaces": session.namespaces,
                "ttl_secs": ttl.num_seconds(),
                "ttl_source": ttl_source,
            });
            if workspace_override {
                detail["workspace_override"] = serde_json::json!(true);
            }
            self.audit("session.pin", &binding.alias, Some(detail))?;
            if let Some(history) = pending_history {
                history.record(&self.home, &binding.alias);
            }
        }
        Ok(session)
    }

    fn write_session_file(&self, path: &Path, session: &Session) -> Result<()> {
        let backing_type = session
            .backing
            .as_ref()
            .map(|backing| backing.backing_type)
            .ok_or(LocusError::InvalidSeal)?;
        session.verify_backing(backing_type, &self.canonical_session_path(path)?)?;
        let parent = path
            .parent()
            .ok_or_else(|| LocusError::msg("session path has no parent"))?;
        fs::create_dir_all(parent)?;
        // Owner-only temp + rename: the session (control seal) is never
        // readable by others, and rename replaces a symlink planted at the
        // target instead of writing through it.
        let bytes = serde_json::to_string_pretty(session)?;
        crate::fs_atomic::write_private(path, bytes.as_bytes())?;
        // Make the rename itself durable.
        crate::fs_atomic::sync_dir(parent)?;
        Ok(())
    }

    fn canonical_session_path(&self, path: &Path) -> Result<PathBuf> {
        let sessions_dir = self.sessions_dir();
        let sessions = fs::canonicalize(&sessions_dir)?;
        let parent = path
            .parent()
            .ok_or_else(|| LocusError::msg("session path has no parent"))?;
        // Every store-built session path sits directly in `sessions/`; its
        // parent then canonicalizes to `sessions` by construction, so only a
        // parent spelled differently needs its own realpath (one per pin read
        // on the prompt hot path).
        if parent != sessions_dir && fs::canonicalize(parent)? != sessions {
            return Err(LocusError::InvalidSeal);
        }
        let file_name = path.file_name().ok_or(LocusError::InvalidSeal)?;
        Ok(sessions.join(file_name))
    }

    fn backing_type_for_path(&self, path: &Path) -> Result<SessionBackingType> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(LocusError::InvalidSeal)?;
        if name == "active.json" {
            Ok(SessionBackingType::Active)
        } else if name.starts_with("run-") && name.ends_with(".json") {
            Ok(SessionBackingType::Run)
        } else if name.starts_with("ci-") && name.ends_with(".json") {
            Ok(SessionBackingType::Ci)
        } else {
            Err(LocusError::InvalidSeal)
        }
    }

    fn read_session_file(&self, path: &Path, backing_type: SessionBackingType) -> Result<Session> {
        Ok(self.read_session_resolved(path, backing_type)?.session)
    }

    /// Read and backing-check the session at `path`, returning it with the
    /// canonical path it was read from (the path its backing was verified
    /// against), so callers do not resolve that path a second time.
    fn read_session_resolved(
        &self,
        path: &Path,
        backing_type: SessionBackingType,
    ) -> Result<ResolvedSession> {
        let canonical = self.canonical_session_path(path)?;
        let fix = match backing_type {
            SessionBackingType::Active => {
                "clear it with `locus leave --force`, then `locus enter <alias>`"
            }
            _ => "delete it and start a new session with `locus run` or `locus ci run`",
        };
        let raw = fs::read_to_string(&canonical).map_err(|e| {
            LocusError::damaged_state("session file", &canonical, Some(&e), None, fix)
        })?;
        let session: Session = serde_json::from_str(&raw).map_err(|e| {
            LocusError::damaged_state("session file", &canonical, None, Some(&e), fix)
        })?;
        session.verify_backing(backing_type, &canonical)?;
        Ok(ResolvedSession {
            session,
            path: canonical,
            backing_type,
        })
    }

    fn save_session_at(&self, path: &Path, session: &Session) -> Result<()> {
        let mut sealed = session.clone();
        sealed.reseal(&self.seal_key()?);
        self.write_session_file(path, &sealed)
    }

    /// Resolve bare pin target: workspace `default_binding`, then opt-in git remote autopin.
    pub fn resolve_auto_pin(&self, cwd: &Path) -> Result<AutoPinTarget> {
        autopin::resolve_auto_pin(cwd, &self.home)
    }

    /// Pin using workspace default or (if enabled) git remote autopin.
    ///
    /// Autopin never uses `force` — allowlist blocks are skipped at resolve time.
    pub fn pin_auto(&self, cwd: &Path, client: Option<String>, force: bool) -> Result<Session> {
        self.pin_auto_with_ttl(cwd, client, force, None)
    }

    /// [`Store::pin_auto`] with an explicit auto-leave TTL request, capped by
    /// the resolved binding's `policy.max_ttl`.
    pub fn pin_auto_with_ttl(
        &self,
        cwd: &Path,
        client: Option<String>,
        force: bool,
        ttl: Option<Duration>,
    ) -> Result<Session> {
        let target = self.resolve_auto_pin(cwd)?;
        let use_force = match &target.source {
            PinSource::Autopin { .. } => false,
            _ => force,
        };
        self.pin_with_opts_source(
            &target.alias,
            cwd,
            client,
            use_force,
            None,
            true,
            SessionBackingType::Active,
            Some(self.active_session_path()),
            Some(target.source),
            ttl,
            SessionAuthority::LocalControl,
        )
    }

    /// Why an auto-pin requested by an agent/MCP runtime is always refused.
    ///
    /// Workspace `.locus.toml` defaults and the `LOCUS_AUTO_PIN` /
    /// `LOCUS_MCP_AUTO_PIN` knobs are advisory hints only: the workspace file
    /// is repo-local (agent-writable), and executor authority is bound to an
    /// operator-supervised launch of a specific session generation, so an
    /// agent-facing process can neither prove operator intent nor validate a
    /// session it minted for itself. Until an explicit operator-delegation
    /// design exists, this fails closed with an honest error instead of a
    /// transient-looking "unavailable".
    pub fn auto_pin_refusal() -> LocusError {
        LocusError::msg(
            "auto-pin requires operator delegation, which is not available: an agent/MCP \
             process cannot self-issue session authority (workspace `.locus.toml` defaults \
             are advisory hints only) — a human must run `locus enter <alias>` or \
             `locus pin <alias>`",
        )
    }

    /// The operator pin in `sessions/active.json`, ignoring any
    /// `LOCUS_SESSION_ID` override: the session `leave` and `pin` act on.
    /// Read-only (for `--dry-run` plans).
    pub fn active_pin_session(&self) -> Result<Option<Session>> {
        self.read_active_session_file()
    }

    /// Read `sessions/active.json` only (ignores `LOCUS_SESSION_ID`).
    fn read_active_session_file(&self) -> Result<Option<Session>> {
        let path = self.active_session_path();
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(
            self.read_session_file(&path, SessionBackingType::Active)?,
        ))
    }

    /// Resolve the current pin.
    ///
    /// When `LOCUS_SESSION_ID` is set (CI mint / child of `ci run`), that
    /// session is used **exclusively** — fail closed if missing (no fallthrough
    /// to `active.json`). Otherwise load `sessions/active.json`.
    pub fn resolve_active_session(&self) -> Result<Option<ResolvedSession>> {
        // In tests, serialize with cases that mutate LOCUS_SESSION_ID
        // (re-entrant for the same thread so holders can call require_active).
        #[cfg(test)]
        let _env_guard = tests::SessionEnvLock::acquire();

        if let Some(id) = env_selected_session_id() {
            return self.load_session_by_id_resolved(&id);
        }
        let path = self.active_session_path();
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(self.read_session_resolved(
            &path,
            SessionBackingType::Active,
        )?))
    }

    pub fn active_session(&self) -> Result<Option<Session>> {
        Ok(self
            .resolve_active_session()?
            .map(|resolved| resolved.session))
    }

    pub fn require_active(&self) -> Result<Session> {
        Ok(self.require_active_resolved()?.session)
    }

    /// [`Store::require_active`] plus the canonical session path, so a caller
    /// can freeze that file without resolving and validating the pin again.
    pub fn require_active_resolved(&self) -> Result<ResolvedSession> {
        let key = self.seal_key()?;
        match self.resolve_active_session()? {
            None => Err(LocusError::NotPinned),
            Some(resolved) => {
                resolved.session.verify(&key)?;
                self.validate_session_authority(&resolved.session)?;
                Ok(resolved)
            }
        }
    }

    /// Like [`Store::require_active`] but for an explicit sealed session id
    /// (CI mints / MCP tenant grants). Fails closed on unknown id, invalid
    /// seal, expiry, or missing session authority. Frozen sessions still
    /// return so callers can gate on drift.
    pub fn require_session_by_id(&self, session_id: &str) -> Result<Session> {
        let key = self.seal_key()?;
        match self.load_session_by_id_resolved(session_id)? {
            None => Err(LocusError::NotPinned),
            Some(resolved) => {
                resolved.session.verify(&key)?;
                self.validate_session_authority(&resolved.session)?;
                Ok(resolved.session)
            }
        }
    }

    /// Like [`require_active`] but ignores freeze (seal + expiry only).
    /// Used by doctor / whoami reporting so frozen pins remain inspectable.
    pub fn require_active_allow_frozen(&self) -> Result<Session> {
        let key = self.seal_key()?;
        match self.resolve_active_session()? {
            None => Err(LocusError::NotPinned),
            Some(resolved) => {
                resolved.session.verify_seal(&key)?;
                self.validate_session_authority(&resolved.session)?;
                Ok(resolved.session)
            }
        }
    }

    /// `locus autopin suggest --apply`: write the current suggestion as
    /// `default_binding` in the workspace `.locus.toml`.
    ///
    /// Requires the operator control capability (same gate as other control
    /// actions), so an agent cannot widen its own default. The suggestion is
    /// recomputed here from the live remote, never from a cached report. The
    /// write is atomic: a `create_new` + `O_NOFOLLOW` temp file in the same
    /// directory, then a rename; a symlinked `.locus.toml` is refused.
    /// Returns the report and the file written.
    pub fn autopin_apply_suggestion(
        &self,
        cwd: &Path,
    ) -> Result<(crate::autopin_suggest::SuggestReport, PathBuf)> {
        authority_anchor::authorize_control(&self.home)?;
        let (report, file) = self.autopin_suggestion_plan(cwd)?;
        let alias = report.suggestion.as_deref().expect("validated suggestion");
        let binding = self.load_binding(alias)?;
        write_default_binding(&file, &binding)?;
        Ok((report, file))
    }

    /// Read-only validation shared by apply and its dry-run. In particular,
    /// never propose a default that the workspace's pin-time gate would deny.
    pub fn autopin_suggestion_plan(
        &self,
        cwd: &Path,
    ) -> Result<(crate::autopin_suggest::SuggestReport, PathBuf)> {
        let report = crate::autopin_suggest::suggest(&self.home, cwd)?;
        let Some(alias) = report.suggestion.clone() else {
            return Err(LocusError::msg(format!(
                "no autopin suggestion to apply ({}); nothing was written. Pin by hand with `locus enter <alias>`, or re-check with `locus autopin suggest`",
                report.reason
            )));
        };
        // Must name a real binding; never write a dangling default.
        let binding = self.load_binding(&alias)?;
        let file = apply_target(cwd)?;
        if let Some((text, _)) = read_locus_toml_nofollow(&file)? {
            let cfg = WorkspaceConfig::parse(&text)?;
            if !cfg.allows(&binding.alias) && !cfg.allows(&binding.id) {
                return Err(LocusError::binding_not_allowed(
                    &binding.alias,
                    &file,
                    &cfg.allowed_bindings,
                ));
            }
        }
        Ok((report, file))
    }

    pub fn leave(&self) -> Result<Option<Session>> {
        authority_anchor::authorize_control(&self.home)?;
        // Always operates on active.json — not LOCUS_SESSION_ID overrides.
        let path = self.active_session_path();
        if !path.exists() {
            return Ok(None);
        }
        let session = self.read_active_session_file()?;
        if let Some(ref s) = session {
            let key = self.seal_key()?;
            let authentic = s.seal_version == crate::session::CURRENT_SEAL_VERSION
                && s.authority != SessionAuthority::LegacyUntrusted
                && key.verify(&s.material(), &s.seal);
            if authentic && s.is_expired() {
                // Expired pin: nothing left to authorize. Its broker
                // generation may already be gone, so revoke best-effort and
                // clear it like an absent pin.
                if s.authority != SessionAuthority::LocalControl {
                    return Err(local_control_required("leave active session"));
                }
                let _ = self.revoke_session_authority(s);
                self.remove_worker_home_if_safe(&s.worker_home);
                self.audit(
                    "session.leave",
                    &s.binding_alias,
                    Some(serde_json::json!({
                        "session_id": s.session_id,
                        "expired": true,
                        "expires_at": s.expires_at.to_rfc3339(),
                    })),
                )?;
                crate::pin_history::record_leave(&self.home, &s.binding_alias, None);
                fs::remove_file(&path)?;
                return Ok(session);
            }
            if authentic {
                self.validate_session_authority(s)?;
                if s.authority != SessionAuthority::LocalControl {
                    return Err(local_control_required("leave active session"));
                }
            }
            self.revoke_session_authority(s)?;
            // Best-effort cleanup of worker home (canonicalized containment check)
            self.remove_worker_home_if_safe(&s.worker_home);
            self.audit(
                "session.leave",
                &s.binding_alias,
                Some(serde_json::json!({ "session_id": s.session_id })),
            )?;
            let session_dir = match &s.source {
                PinSource::Dir { path } => Some(PathBuf::from(path)),
                _ => None,
            };
            crate::pin_history::record_leave(&self.home, &s.binding_alias, session_dir.as_deref());
        }
        fs::remove_file(path)?;
        Ok(session)
    }

    /// Forcibly clear the active session even when its seal is invalid, the
    /// authority anchor is unavailable, or the supervising broker is gone
    /// (`locus leave --force`).
    ///
    /// Recovery hatch for the supervisor-anchor wedge: a pin minted under a
    /// now-dead supervisor leaves `leave` / `status` / `doctor` failing closed
    /// with no built-in teardown. This path requires the operator control
    /// capability (like normal [`leave`](Self::leave)) but never requires the
    /// wedged session to validate. The capability is authenticated against the
    /// best available verifier — the live broker when anything answers its
    /// endpoint, else the persisted operator capability; when neither exists
    /// (the `--no-persist-capability` strict posture) teardown additionally
    /// requires the explicit `allow_unverified` acknowledgement
    /// (`locus leave --force --no-verifier`). It only deletes session state —
    /// `sessions/active.json` plus the session's worker home — and audits
    /// `session.force_leave`; it never mints or refreshes any authority.
    pub fn force_leave(&self, reason: &str, allow_unverified: bool) -> Result<ForceLeaveOutcome> {
        authority_anchor::authorize_control_teardown(&self.home, allow_unverified)?;
        // Always operates on active.json — never LOCUS_SESSION_ID overrides.
        let path = self.active_session_path();
        if !path.exists() {
            return Ok(ForceLeaveOutcome {
                cleared: false,
                session_id: None,
                binding_alias: None,
                diagnosis: Vec::new(),
            });
        }
        // Best-effort parse: a corrupt file must still be removable.
        let parsed: Option<Session> = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let mut diagnosis: Vec<String> = Vec::new();
        match parsed {
            None => diagnosis.push("unreadable_session".into()),
            Some(ref session) => {
                match self.seal_key() {
                    Err(_) => diagnosis.push("seal_key_unavailable".into()),
                    Ok(key) => match session.verify_seal(&key) {
                        Ok(()) => {}
                        Err(LocusError::SessionExpired(_)) => {
                            diagnosis.push("session_expired".into())
                        }
                        Err(LocusError::LegacySessionSeal) => diagnosis.push("legacy_seal".into()),
                        Err(_) => diagnosis.push("invalid_seal".into()),
                    },
                }
                match self.validate_session_authority(session) {
                    Ok(_) => {}
                    Err(LocusError::AuthorityAnchorMismatch) => {
                        diagnosis.push("anchor_mismatch".into())
                    }
                    Err(_) => diagnosis.push("anchor_unavailable".into()),
                }
                // Best-effort revocation + worker-home cleanup: failures must
                // not block teardown (the broker may be gone entirely). The
                // worker home is only removed when it canonicalizes to a
                // path under this store's workers/ root (fail closed).
                let _ = self.revoke_session_authority(session);
                self.remove_worker_home_if_safe(&session.worker_home);
            }
        }
        // The removal of active.json is what defines a successful force-leave
        // — perform it first, then audit what actually happened. A failed
        // removal is audited as a failure (best-effort) and surfaced.
        if let Err(remove_err) = fs::remove_file(&path) {
            let _ = self.audit(
                "session.force_leave_failed",
                parsed
                    .as_ref()
                    .map(|s| s.binding_alias.as_str())
                    .unwrap_or("-"),
                Some(serde_json::json!({
                    "session_id": parsed.as_ref().map(|s| s.session_id.clone()),
                    "reason": reason,
                    "diagnosis": diagnosis,
                    "error": remove_err.to_string(),
                })),
            );
            return Err(remove_err.into());
        }
        self.audit(
            "session.force_leave",
            parsed
                .as_ref()
                .map(|s| s.binding_alias.as_str())
                .unwrap_or("-"),
            Some(serde_json::json!({
                "session_id": parsed.as_ref().map(|s| s.session_id.clone()),
                "reason": reason,
                "diagnosis": diagnosis,
            })),
        )?;
        Ok(ForceLeaveOutcome {
            cleared: true,
            session_id: parsed.as_ref().map(|s| s.session_id.clone()),
            binding_alias: parsed.map(|s| s.binding_alias),
            diagnosis,
        })
    }

    // ── Engagements ───────────────────────────────────────────────────────

    /// Create a client engagement: binding template + sidecar meta + optional workspace/README.
    ///
    /// Does not resolve or store secrets — `phm:` stubs only. Fast path for firm onboarding.
    pub fn engagement_init(
        &self,
        alias: &str,
        tenant: &str,
        cwd: &Path,
        write_workspace: bool,
        write_readme: bool,
        force: bool,
    ) -> Result<EngagementInitResult> {
        self.require_local_control("initialize engagement")?;
        let EngagementInitPlan {
            workspace_path: workspace_target,
            ..
        } = self.engagement_init_preflight(
            alias,
            tenant,
            cwd,
            write_workspace,
            write_readme,
            force,
        )?;
        let workspace_target = workspace_target.unwrap_or_else(|| cwd.join(".locus.toml"));
        let locus_dir = cwd.join(".locus");
        // Staged before the binding is saved: an unwritable project directory
        // (or a directory where `.locus.toml` should be) fails here, with
        // nothing created.
        let staged_workspace = if write_workspace {
            let cfg = WorkspaceConfig {
                version: 1,
                default_binding: Some(alias.to_string()),
                allowed_bindings: vec![alias.to_string()],
                require_pin: true,
                child_rss_cap_bytes: None,
            };
            Some(crate::workspace::stage_file_replace(
                &workspace_target,
                cfg.to_toml()?.as_bytes(),
            )?)
        } else {
            None
        };

        let binding = client_binding_template(alias, tenant);
        let path = self.save_binding(&binding)?;

        let mut meta = EngagementMeta::open(alias, tenant);
        meta.description = Some(format!("{tenant} client engagement"));
        engagement::write_meta(&self.engagements_dir(), &meta)?;

        let workspace_path = match staged_workspace {
            Some(staged) => Some(staged.commit()?),
            None => None,
        };

        let mut readme_path = None;
        if write_readme {
            fs::create_dir_all(&locus_dir)?;
            let rp = locus_dir.join("README.md");
            if crate::workspace::path_entry_exists(&rp) && !force {
                // Non-fatal: binding already created
            } else {
                let staged = crate::workspace::stage_file_replace(
                    &rp,
                    engagement_readme(alias, tenant).as_bytes(),
                )?;
                readme_path = Some(staged.commit()?);
            }
        }

        self.audit(
            "engagement.init",
            alias,
            Some(serde_json::json!({
                "tenant": tenant,
                "binding_path": path.display().to_string(),
                "workspace": workspace_path.as_ref().map(|p| p.display().to_string()),
            })),
        )?;

        Ok(EngagementInitResult {
            alias: alias.to_string(),
            tenant: tenant.to_string(),
            binding_path: path,
            workspace_path,
            readme_path,
            credentials: binding
                .providers
                .iter()
                .map(|p| crate::credential::credential_metadata(&p.credential_ref))
                .collect(),
        })
    }

    /// Every refusal of [`Store::engagement_init`], checked before its first
    /// write, and the files it would create. Read-only (no control gate):
    /// `locus engagement init --dry-run` plans through it.
    pub fn engagement_init_preflight(
        &self,
        alias: &str,
        tenant: &str,
        cwd: &Path,
        write_workspace: bool,
        write_readme: bool,
        force: bool,
    ) -> Result<EngagementInitPlan> {
        validate_name_component("alias", alias)?;
        if tenant.trim().is_empty() {
            return Err(LocusError::msg(
                "tenant must be non-empty: pass `--tenant <name>`",
            ));
        }

        let binding_path = self.bindings_dir().join(format!("{alias}.toml"));
        if binding_path.exists() && !force {
            return Err(LocusError::msg(format!(
                "binding '{alias}' already exists; nothing written — inspect it with \
                 `locus binding show {alias}`, overwrite it with \
                 `locus engagement init {alias} --tenant <tenant> --force`, or choose another alias"
            )));
        }

        // Pre-flight every refusal BEFORE the first write: a `.locus.toml`
        // conflict found after the binding was saved left a half-created
        // engagement whose retry then failed on "binding already exists".
        // Existence is checked without following a final symlink: a dangling
        // `.locus.toml` link reads as absent through `exists()`, and writing
        // through it created the link's target outside the project.
        let workspace_target = cwd.join(".locus.toml");
        if write_workspace && crate::workspace::path_entry_exists(&workspace_target) && !force {
            return Err(LocusError::msg(format!(
                "{} already exists — nothing was created; re-run with --force to overwrite it, \
                 or without --workspace to keep it",
                workspace_target.display()
            )));
        }
        let locus_dir = cwd.join(".locus");
        if write_readme {
            match fs::symlink_metadata(&locus_dir) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => {
                    return Err(LocusError::msg(format!(
                        "{} exists and is not a plain directory — nothing was created; move it aside \
                         or re-run with --no-readme",
                        locus_dir.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let readme = locus_dir.join("README.md");
        Ok(EngagementInitPlan {
            binding_path,
            meta_path: self.engagements_dir().join(format!("{alias}.json")),
            workspace_path: write_workspace.then_some(workspace_target),
            // An existing README is kept unless --force (non-fatal skip).
            readme_path: (write_readme && (force || !crate::workspace::path_entry_exists(&readme)))
                .then_some(readme),
        })
    }

    /// Close an engagement: leave if active, mark closed_at, optional audit archive.
    ///
    /// Does **not** delete Phantom vault secrets or the binding file.
    pub fn engagement_close(&self, alias: &str, archive: bool) -> Result<EngagementCloseResult> {
        self.require_local_control("close engagement")?;
        validate_name_component("alias", alias)?;
        // Ensure binding exists (or meta-only close of known alias)
        let binding = self.load_binding(alias).ok();
        let tenant = binding
            .as_ref()
            .map(|b| b.tenant.clone())
            .or_else(|| {
                engagement::read_meta(&self.engagements_dir(), alias)
                    .ok()
                    .flatten()
                    .map(|m| m.tenant)
            })
            .unwrap_or_else(|| alias.to_string());

        if binding.is_none() && engagement::read_meta(&self.engagements_dir(), alias)?.is_none() {
            return Err(LocusError::BindingNotFound(alias.into()));
        }

        let mut left_session = false;
        if let Some(session) = self.active_session()? {
            if session.binding_alias == alias {
                let _ = self.leave()?;
                left_session = true;
            }
        }

        let mut archive_path = None;
        if archive {
            let ap = self.archive_audit_for_binding(alias)?;
            archive_path = Some(ap.display().to_string());
        }

        let mut meta = engagement::read_meta(&self.engagements_dir(), alias)?
            .unwrap_or_else(|| EngagementMeta::open(alias, &tenant));
        meta.mark_closed(archive_path.clone());
        engagement::write_meta(&self.engagements_dir(), &meta)?;

        self.audit(
            "engagement.close",
            alias,
            Some(serde_json::json!({
                "tenant": tenant,
                "archive": archive_path,
                "left_session": left_session,
            })),
        )?;

        Ok(EngagementCloseResult {
            alias: alias.to_string(),
            tenant,
            closed_at: meta.closed_at.clone().unwrap_or_default(),
            left_session,
            archive_path,
            checklist: close_checklist(alias),
        })
    }

    /// Filter audit events for a binding into `$LOCUS_HOME/archives/<alias>-<date>.jsonl`.
    pub fn archive_audit_for_binding(&self, alias: &str) -> Result<PathBuf> {
        self.require_local_control("archive engagement audit")?;
        validate_name_component("alias", alias)?;
        let events = self.read_audit_events()?;
        let matched: Vec<_> = events.into_iter().filter(|e| e.binding == alias).collect();
        fs::create_dir_all(self.archives_dir())?;
        let date = Utc::now().format("%Y%m%d");
        let path = self.archives_dir().join(format!("{alias}-{date}.jsonl"));
        ensure_under_dir(&self.archives_dir(), &path)?;
        let mut lines = String::new();
        for e in &matched {
            lines.push_str(&serde_json::to_string(e)?);
            lines.push('\n');
        }
        crate::fs_atomic::write_private(&path, lines.as_bytes())?;
        self.audit(
            "engagement.archive",
            alias,
            Some(serde_json::json!({
                "path": path.display().to_string(),
                "events": matched.len(),
            })),
        )?;
        Ok(path)
    }

    // ── Whoami / isolation surface ────────────────────────────────────────

    /// Public identity snapshot for the active pin — never secrets.
    ///
    /// Frozen sessions are still reported (with `frozen=true`) so operators can
    /// diagnose drift without a hard error.
    pub fn whoami(&self) -> Result<Whoami> {
        let session = self.require_active_allow_frozen()?;
        self.whoami_from_session(session)
    }

    /// [`Store::whoami`] for an explicit resolved session (MCP tenant grants).
    /// Same checks as the active path: seal verify + session authority
    /// validation; frozen sessions still report (`frozen=true`).
    pub fn whoami_for(&self, resolved: &ResolvedSession) -> Result<Whoami> {
        let key = self.seal_key()?;
        resolved.session.verify_seal(&key)?;
        self.validate_session_authority(&resolved.session)?;
        self.whoami_from_session(resolved.session.clone())
    }

    fn whoami_from_session(&self, session: Session) -> Result<Whoami> {
        let binding = self.load_binding(&session.binding_alias)?;
        Self::whoami_from_parts(session, &binding)
    }

    /// [`Store::check_drift_and_freeze`] followed by [`Store::whoami`], for
    /// `locus status` and `locus whoami` (the shell prompt hook runs
    /// `status --oneline` on every prompt). Same checks and outcomes, but the
    /// pin is read and parsed once, the broker is asked once and the binding
    /// is loaded once; the two separate calls did each of those two or three
    /// times.
    ///
    /// `Ok(None)` means unpinned. The drift check runs only when the seal
    /// (expiry aside) and the broker both accept the session: otherwise it
    /// can never freeze, and these callers discarded its report anyway. A
    /// freeze asks the broker again before writing (see
    /// [`Store::check_drift_and_freeze_fresh`]); the frozen pin is then
    /// re-read and checked from scratch.
    pub fn check_pin(&self) -> Result<Option<PinCheck>> {
        let Some(resolved) = self.resolve_active_session()? else {
            return Ok(None);
        };
        let key = self.seal_key()?;
        let seal = resolved.session.verify_seal(&key);
        let seal_ok = seal.is_ok();
        let seal_usable = matches!(seal, Ok(()) | Err(LocusError::SessionExpired(_)));
        let authority = self.validate_session_authority(&resolved.session);
        let binding = self.load_binding(&resolved.session.binding_alias);

        if seal_usable && authority.is_ok() {
            // Drift-check errors were always ignored here (`let _ =`).
            let drift =
                self.check_drift_and_freeze_inner(&resolved, true, binding.as_ref().ok(), None);
            if drift.is_ok_and(|d| d.frozen) && !resolved.session.frozen {
                return Ok(self.resolve_active_session()?.map(|fresh| PinCheck {
                    seal_ok: fresh.session.verify_seal(&key).is_ok(),
                    whoami: self.whoami_for(&fresh),
                    session: fresh.session,
                }));
            }
        }

        let whoami = seal
            .and(authority)
            .and(binding)
            .and_then(|binding| Self::whoami_from_parts(resolved.session.clone(), &binding));
        Ok(Some(PinCheck {
            session: resolved.session,
            seal_ok,
            whoami,
        }))
    }

    /// Build a [`Whoami`] from a session + its binding already verified by a
    /// caller-side check ([`Store::check_drift_and_freeze_checked`]): skips
    /// the second session read, seal verify, broker round trip and binding
    /// parse [`Store::whoami`] would repeat. `binding` must be
    /// `session.binding_alias`'s — the pair is trusted as already proven.
    pub fn whoami_from_parts(session: Session, binding: &Binding) -> Result<Whoami> {
        let backing = session.backing.as_ref().ok_or(LocusError::InvalidSeal)?;
        let expires_in_secs = session.expires_in_secs();
        Ok(Whoami {
            session_id: session.session_id,
            binding_alias: session.binding_alias,
            binding_id: session.binding_id,
            tenant: session.tenant,
            principal: session.principal,
            providers: binding.providers.iter().map(ProviderView::from).collect(),
            expires_at: session.expires_at.to_rfc3339(),
            expires_in_secs,
            worker_home: session.worker_home,
            seal_ok: true,
            seal: session.seal,
            authority: match session.authority {
                SessionAuthority::LocalControl => "local_control",
                SessionAuthority::Delegated => "delegated",
                SessionAuthority::LegacyUntrusted => "legacy_untrusted",
            }
            .into(),
            authority_anchor_ok: true,
            backing_type: backing.backing_type,
            backing_path: backing.canonical_path.clone(),
            frozen: session.frozen,
            frozen_reason: session.frozen_reason,
            mode: match session.mode {
                SessionMode::Exclusive => "exclusive".into(),
                SessionMode::Namespaced => "namespaced".into(),
            },
            namespaces: session.namespaces,
        })
    }

    /// Test shorthand: [`Self::verify_runtime_for`] on the active pin, or
    /// [`RuntimeDrift::unpinned`] when there is none.
    #[cfg(test)]
    pub fn verify_runtime(&self) -> Result<RuntimeDrift> {
        match self.resolve_active_session()? {
            Some(resolved) => self.verify_runtime_for(&resolved),
            None => Ok(RuntimeDrift::unpinned()),
        }
    }

    /// Continuous identity check against an explicit resolved session (the
    /// active pin, MCP tenant grants): re-load the binding and report drift.
    ///
    /// Never returns secrets. Does **not** mutate the session (see
    /// [`check_drift_and_freeze`]). No `active.json` involvement.
    pub fn verify_runtime_for(&self, resolved: &ResolvedSession) -> Result<RuntimeDrift> {
        self.verify_runtime_inner(resolved, false, None, None)
    }

    /// Seal and broker checks, optionally reusing a validation and binding the
    /// caller just produced for this same session value.
    ///
    /// `authority_already_validated` skips the broker round trip. It does not
    /// skip the seal HMAC. `known_binding` is used only when its alias is the
    /// session's binding alias; otherwise the file is loaded again. A shared
    /// id with a different alias is not reused.
    ///
    /// `checked`, when given, receives every binding the check compared
    /// against the pin, keyed by alias in [`Session::all_aliases`] order. It is
    /// only meaningful when the returned drift is `ok`.
    fn verify_runtime_inner(
        &self,
        resolved: &ResolvedSession,
        authority_already_validated: bool,
        known_binding: Option<&Binding>,
        mut checked: Option<&mut Vec<(String, Binding)>>,
    ) -> Result<RuntimeDrift> {
        let key = self.seal_key()?;
        let mut drift = empty_runtime_drift();
        let session = resolved.session.clone();

        drift.pinned = true;
        drift.backing_ok = true;
        drift.backing_type = Some(resolved.backing_type);
        drift.backing_path = Some(resolved.path.display().to_string());
        drift.authority = Some(
            match session.authority {
                SessionAuthority::LocalControl => "local_control",
                SessionAuthority::Delegated => "delegated",
                SessionAuthority::LegacyUntrusted => "legacy_untrusted",
            }
            .into(),
        );
        drift.session_id = Some(session.session_id.clone());
        drift.binding_alias = Some(session.binding_alias.clone());
        drift.binding_id_session = Some(session.binding_id.clone());
        drift.tenant_session = Some(session.tenant.clone());
        drift.expired = session.is_expired();
        drift.frozen = session.frozen;

        // Use seal-only verify so we still detect material drift on frozen pins.
        match session.verify_seal(&key) {
            Ok(()) => drift.seal_ok = true,
            Err(LocusError::InvalidSeal | LocusError::LegacySessionSeal) => {
                drift.seal_ok = false;
                drift.issues.push("invalid_seal".into());
            }
            Err(LocusError::SessionExpired(_)) => {
                drift.seal_ok = true;
                drift.issues.push("session_expired".into());
            }
            Err(e) => {
                drift.issues.push(format!("session_verify: {e}"));
            }
        }
        if drift.expired && !drift.issues.iter().any(|i| i == "session_expired") {
            drift.issues.push("session_expired".into());
        }
        if drift.frozen {
            drift.issues.push("session_frozen".into());
        }

        if authority_already_validated {
            drift.authority_anchor_ok = true;
        } else {
            match self.validate_session_authority(&session) {
                Ok(_) => drift.authority_anchor_ok = true,
                Err(LocusError::AuthorityAnchorMismatch) => {
                    drift.issues.push("authority_anchor_mismatch".into())
                }
                Err(LocusError::ExecutorAuthorityUnavailable(_)) => {
                    drift.issues.push("executor_authority_unavailable".into())
                }
                Err(_) => drift.issues.push("authority_anchor_unavailable".into()),
            }
        }

        let use_known = known_binding.is_some_and(|binding| binding.alias == session.binding_alias);
        let loaded_binding = if use_known {
            None
        } else {
            match self.load_binding(&session.binding_alias) {
                Ok(binding) => Some(binding),
                Err(_) => {
                    drift.issues.push("binding_missing".into());
                    None
                }
            }
        };
        let binding_for_drift = if use_known {
            known_binding
        } else {
            loaded_binding.as_ref()
        };
        if let Some(binding) = binding_for_drift {
            drift.binding_present = true;
            drift.binding_id_file = Some(binding.id.clone());
            drift.tenant_file = Some(binding.tenant.clone());
            drift.binding_id_match = binding.id == session.binding_id;
            drift.tenant_match = binding.tenant == session.tenant;
            if !drift.binding_id_match {
                drift.issues.push("binding_id_drift".into());
            }
            if !drift.tenant_match {
                drift.issues.push("tenant_drift".into());
            }

            // Provider / full material fingerprint
            let fp_now = binding_fingerprint(binding);
            if let Some(ref fp_pin) = session.binding_fp {
                if fp_now != *fp_pin {
                    drift.providers_match = false;
                    if !drift.issues.iter().any(|i| i == "providers_drift") {
                        drift.issues.push("providers_drift".into());
                    }
                }
            } else if !drift.binding_id_match || !drift.tenant_match {
                // Legacy sessions without fp: id/tenant already covered
                drift.providers_match = drift.binding_id_match && drift.tenant_match;
            }

            drift.providers = binding.providers.iter().map(ProviderView::from).collect();
        }
        if let Some(out) = checked.as_deref_mut() {
            let primary = loaded_binding.or_else(|| known_binding.filter(|_| use_known).cloned());
            if let Some(binding) = primary {
                out.push((session.binding_alias.clone(), binding));
            }
        }

        // Namespaced secondary bindings
        for (i, alias) in session.namespaces.iter().enumerate() {
            match self.load_binding(alias) {
                Ok(b) => {
                    let fp_now = binding_fingerprint(&b);
                    let fp_pin = session.namespace_fps.get(i);
                    if fp_pin.is_some_and(|fp| fp != &fp_now) {
                        drift.providers_match = false;
                        if !drift.issues.iter().any(|i| i == "providers_drift") {
                            drift.issues.push("providers_drift".into());
                        }
                        if !drift.issues.iter().any(|i| i == "namespace_drift") {
                            drift.issues.push("namespace_drift".into());
                        }
                    }
                    if let Some(out) = checked.as_deref_mut() {
                        if !out.iter().any(|(a, _)| a == alias) {
                            out.push((alias.clone(), b));
                        }
                    }
                }
                Err(_) => {
                    drift
                        .issues
                        .push(format!("namespace_binding_missing:{alias}"));
                    drift.providers_match = false;
                }
            }
        }

        // ok only when healthy and not frozen and no drift issues
        let blocking: Vec<&str> = drift
            .issues
            .iter()
            .filter(|i| {
                *i != "session_frozen" // frozen alone means not ok, but listed separately
            })
            .map(|s| s.as_str())
            .collect();
        drift.ok = drift.pinned
            && drift.seal_ok
            && drift.authority_anchor_ok
            && drift.backing_ok
            && drift.binding_present
            && drift.binding_id_match
            && drift.tenant_match
            && drift.providers_match
            && !drift.expired
            && !drift.frozen
            && blocking.is_empty();
        Ok(drift)
    }

    /// Verify runtime identity and, if binding material drifted under the
    /// active pin, mark the session **frozen** and persist it.
    ///
    /// Frozen sessions cause privileged ops (exec, tools/call) to fail with
    /// `session_frozen: re-pin` until a human re-pins.
    pub fn check_drift_and_freeze(&self) -> Result<RuntimeDrift> {
        match self.resolve_active_session()? {
            Some(resolved) => self.check_drift_and_freeze_for(&resolved),
            None => Ok(RuntimeDrift::unpinned()),
        }
    }

    /// [`Store::check_drift_and_freeze`] against an explicit resolved session
    /// (MCP tenant grants). A freeze writes ONLY the resolved session's file
    /// (`save_session_at`) — `active.json` and other grants stay untouched.
    pub fn check_drift_and_freeze_for(&self, resolved: &ResolvedSession) -> Result<RuntimeDrift> {
        self.check_drift_and_freeze_inner(resolved, false, None, None)
    }

    /// [`Store::check_drift_and_freeze_for`] that also returns, when the pin
    /// is healthy (`drift.ok`), the session and every binding the check just
    /// compared against it, keyed by alias in [`Session::all_aliases`] order.
    ///
    /// For callers that would otherwise follow a healthy drift check with
    /// [`Store::require_active`] (or [`Store::require_session_by_id`]) and a
    /// load of each binding: MCP `tools/list` and `tools/call`. A healthy
    /// drift already proved what those prove (seal, expiry, not frozen,
    /// broker authority, every binding present and matching its pinned
    /// fingerprint), so the second pin read, broker round trip and binding
    /// parses were the same verdict paid for twice per request.
    ///
    /// `None` whenever the drift is not `ok` (including a freeze this call
    /// wrote), so a caller can never get a session the check refused.
    pub fn check_drift_and_freeze_checked(
        &self,
        resolved: &ResolvedSession,
    ) -> Result<(RuntimeDrift, Option<PinnedBindings>)> {
        let mut bindings = Vec::new();
        let drift =
            self.check_drift_and_freeze_inner(resolved, false, None, Some(&mut bindings))?;
        let complete = bindings.iter().map(|(alias, _)| alias.as_str()).eq(resolved
            .session
            .all_aliases()
            .iter()
            .map(String::as_str));
        let checked = (drift.ok && complete).then(|| (resolved.session.clone(), bindings));
        Ok((drift, checked))
    }

    /// Drift check for a session [`Store::require_active_resolved`] just
    /// accepted, using the binding already loaded for that session.
    ///
    /// The seal is checked again. The broker is not contacted on the healthy
    /// path, because that validation just succeeded. A drift that would freeze
    /// the session asks the broker again before writing, and does not freeze
    /// if the generation is no longer current.
    pub fn check_drift_and_freeze_fresh(
        &self,
        resolved: &ResolvedSession,
        binding: &Binding,
    ) -> Result<RuntimeDrift> {
        self.check_drift_and_freeze_inner(resolved, true, Some(binding), None)
    }

    fn check_drift_and_freeze_inner(
        &self,
        resolved: &ResolvedSession,
        authority_already_validated: bool,
        known_binding: Option<&Binding>,
        checked: Option<&mut Vec<(String, Binding)>>,
    ) -> Result<RuntimeDrift> {
        let mut drift = self.verify_runtime_inner(
            resolved,
            authority_already_validated,
            known_binding,
            checked,
        )?;
        if !drift.pinned {
            return Ok(drift);
        }

        let should_freeze = drift.issues.iter().any(|i| {
            matches!(
                i.as_str(),
                "binding_id_drift"
                    | "tenant_drift"
                    | "providers_drift"
                    | "namespace_drift"
                    | "binding_missing"
            ) || i.starts_with("namespace_binding_missing:")
        });

        if should_freeze && drift.seal_ok && drift.backing_ok && drift.authority_anchor_ok {
            if authority_already_validated {
                match self.validate_session_authority(&resolved.session) {
                    Ok(_) => {}
                    Err(LocusError::AuthorityAnchorMismatch) => {
                        drift.authority_anchor_ok = false;
                        drift.issues.push("authority_anchor_mismatch".into());
                        drift.ok = false;
                        return Ok(drift);
                    }
                    Err(LocusError::ExecutorAuthorityUnavailable(_)) => {
                        drift.authority_anchor_ok = false;
                        drift.issues.push("executor_authority_unavailable".into());
                        drift.ok = false;
                        return Ok(drift);
                    }
                    Err(_) => {
                        drift.authority_anchor_ok = false;
                        drift.issues.push("authority_anchor_unavailable".into());
                        drift.ok = false;
                        return Ok(drift);
                    }
                }
            }
            {
                let mut session = resolved.session.clone();
                if !session.frozen {
                    let reason = drift
                        .issues
                        .iter()
                        .find(|i| {
                            matches!(
                                i.as_str(),
                                "binding_id_drift"
                                    | "tenant_drift"
                                    | "providers_drift"
                                    | "namespace_drift"
                                    | "binding_missing"
                            ) || i.starts_with("namespace_binding_missing:")
                        })
                        .cloned()
                        .unwrap_or_else(|| "binding_drift".into());
                    session.freeze(reason.clone());
                    self.save_session_at(&resolved.path, &session)?;
                    self.audit(
                        "session.freeze",
                        &session.binding_alias,
                        Some(serde_json::json!({
                            "session_id": session.session_id,
                            "reason": reason,
                            "issues": drift.issues,
                        })),
                    )?;
                    drift.frozen = true;
                    if !drift.issues.iter().any(|i| i == "session_frozen") {
                        drift.issues.push("session_frozen".into());
                    }
                    drift.ok = false;
                }
            }
        }
        Ok(drift)
    }

    // ── Capability tickets ────────────────────────────────────────────────

    /// Mint a short-lived capability ticket (HMAC over session|binding|tool|exp).
    ///
    /// The returned `ticket_id` is safe for audit logs — it is not raw credential
    /// material. Default TTL is 30s ([`crate::ticket::DEFAULT_TICKET_TTL_SECS`]).
    pub fn mint_capability_ticket(
        &self,
        session_id: &str,
        binding_id: &str,
        tool: &str,
    ) -> Result<CapabilityTicket> {
        let key = self.seal_key()?;
        ticket::mint_ticket(&key, session_id, binding_id, tool, None)
    }

    // ── Audit ─────────────────────────────────────────────────────────────

    pub fn audit(&self, op: &str, binding: &str, detail: Option<serde_json::Value>) -> Result<()> {
        self.audit_line_direct(&audit_event_line(op, binding, detail, None))
    }

    /// The same audit record appended through the live authority broker: the
    /// broker writes the line, acknowledges it, then fsyncs the file on its
    /// own thread — the fsync never lands on this process's exit path. Any
    /// broker-side failure falls back to a direct append + fsync, so the
    /// record and its durability are identical either way.
    pub fn audit_via_broker(
        &self,
        op: &str,
        binding: &str,
        detail: Option<serde_json::Value>,
    ) -> Result<()> {
        if authority_anchor::audit_event(&self.home, op, binding, detail.clone()).is_ok() {
            return Ok(());
        }
        self.audit_line_direct(&audit_event_line(op, binding, detail, None))
    }

    /// Direct append + fsync (the pre-broker path; also the broker's own
    /// fallback when no broker answers).
    fn audit_line_direct(&self, line: &str) -> Result<()> {
        let file = append_audit_line(&self.home, line)?;
        file.sync_all()?;
        Ok(())
    }

    /// [`Store::audit`] for long-running request loops (locus-mcp): the line
    /// is still appended under the audit file lock before returning — the
    /// same ack point [`Store::audit_via_broker`] uses — but the durability
    /// `sync_all` runs on a dedicated flusher thread instead of the request
    /// path. An OS crash or power loss between append and fsync can lose the
    /// line (a process crash cannot: the write has already reached the
    /// kernel); the write ordering and the record are unchanged. During a
    /// burst the flusher paces itself and appends share one sync, so that
    /// window is bounded by `AUDIT_SYNC_MAX_REST` plus one sync. If the
    /// flusher is unavailable, the caller syncs inline. Short-lived CLI
    /// calls also keep the inline fsync.
    pub fn audit_deferred(
        &self,
        op: &str,
        binding: &str,
        detail: Option<serde_json::Value>,
    ) -> Result<()> {
        let file = append_audit_line(&self.home, &audit_event_line(op, binding, detail, None))?;
        // Release the file lock before queueing — the flusher owns the File
        // until it fsyncs, and a still-held lock would stall the next append.
        if file.unlock().is_err() {
            // Lock could not be released for the flusher; pay the sync here
            // rather than leave the record under a held lock.
            file.sync_all()?;
            return Ok(());
        }
        sync_or_defer(file, audit_sync_slot())?;
        Ok(())
    }

    /// Read all audit events (jsonl). Corrupt lines are skipped.
    pub fn read_audit_events(&self) -> Result<Vec<AuditEvent>> {
        let mut out = Vec::new();
        scan_audit_events(&self.audit_path(), |_, ev| {
            out.push(ev);
            std::ops::ControlFlow::Continue(())
        })?;
        Ok(out)
    }

    /// Like [`Store::read_audit_events`] for callers that only count and
    /// classify events (doctor, forensics): `detail` is skipped, not built,
    /// for all but the last `full_tail` events, which are parsed completely.
    /// Validity is identical to the full read (same required fields, corrupt
    /// lines skipped), so counts match; only the per-event JSON tree
    /// allocation is avoided, which dominates on a large log.
    pub fn read_audit_events_light(&self, full_tail: usize) -> Result<Vec<AuditEvent>> {
        // Stream with the shared line loop: no whole-file String, and only the
        // last `full_tail` raw lines are retained for the full re-parse.
        let mut out: Vec<AuditEvent> = Vec::new();
        let mut tail: std::collections::VecDeque<String> =
            std::collections::VecDeque::with_capacity(full_tail + 1);
        for_each_audit_line(&self.audit_path(), |_, line| {
            let l = serde_json::from_str::<AuditLineLight>(line).ok()?;
            out.push(AuditEvent {
                ts: l.ts.into_owned(),
                op: l.op.into_owned(),
                binding: l.binding.into_owned(),
                detail: None,
            });
            if full_tail > 0 {
                // Recycle the evicted line's buffer: one allocation per
                // retained slot instead of one per audit line.
                let mut slot = if tail.len() == full_tail {
                    tail.pop_front().unwrap_or_default()
                } else {
                    String::with_capacity(line.len())
                };
                slot.clear();
                slot.push_str(line);
                tail.push_back(slot);
            }
            Some(std::ops::ControlFlow::Continue(()))
        })?;
        let start = out.len() - tail.len();
        for (ev, line) in out[start..].iter_mut().zip(&tail) {
            if let Ok(full) = serde_json::from_str::<AuditEvent>(line) {
                *ev = full;
            }
        }
        Ok(out)
    }

    /// Single streaming pass for callers that need the event count, per-event
    /// `ts`/`op`/`binding` classification, and a fully parsed tail (doctor).
    /// Unlike [`Store::read_audit_events_light`] nothing is retained per event
    /// but the last `full_tail` raw lines, so a 200k-line log costs the scan
    /// alone, not 600k `String` allocations. Validity and counts are identical
    /// to the full read (same line loop, corrupt lines skipped).
    pub fn scan_audit_tail(
        &self,
        full_tail: usize,
        mut visit: impl FnMut(&str, &str, &str),
    ) -> Result<(usize, Vec<AuditEvent>)> {
        let mut tail: std::collections::VecDeque<String> =
            std::collections::VecDeque::with_capacity(full_tail + 1);
        let total = for_each_audit_line(&self.audit_path(), |_, line| {
            let l = serde_json::from_str::<AuditLineLight>(line).ok()?;
            visit(&l.ts, &l.op, &l.binding);
            if full_tail > 0 {
                let mut slot = if tail.len() == full_tail {
                    tail.pop_front().unwrap_or_default()
                } else {
                    String::with_capacity(line.len())
                };
                slot.clear();
                slot.push_str(line);
                tail.push_back(slot);
            }
            Some(std::ops::ControlFlow::Continue(()))
        })?
        .unwrap_or(0);
        let events = tail
            .iter()
            .filter_map(|l| serde_json::from_str::<AuditEvent>(l).ok())
            .collect();
        Ok((total, events))
    }

    /// The last `last` audit events matching the `locus events` filters (`op`
    /// exact-or-substring, `binding` exact), oldest first — same result as
    /// [`crate::doctor::filter_audit_events`] over [`Store::read_audit_events`], but
    /// streamed: only `ts`/`op`/`binding` are read per line, and only the
    /// `last` surviving lines are parsed in full, so a 200k-line log costs one
    /// light pass instead of a JSON tree per event.
    pub fn tail_audit_events(
        &self,
        last: usize,
        op_substr: Option<&str>,
        binding: Option<&str>,
    ) -> Result<Vec<AuditEvent>> {
        let mut keep: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        for_each_audit_line(&self.audit_path(), |_, line| {
            let light = serde_json::from_str::<AuditLineLight>(line).ok()?;
            let matches = op_substr.is_none_or(|o| light.op.contains(o))
                && binding.is_none_or(|b| light.binding == b);
            if matches && last > 0 {
                // Recycle the evicted line's buffer rather than allocating per
                // matching line of a large log.
                let mut slot = if keep.len() == last {
                    keep.pop_front().unwrap_or_default()
                } else {
                    String::with_capacity(line.len())
                };
                slot.clear();
                slot.push_str(line);
                keep.push_back(slot);
            }
            Some(std::ops::ControlFlow::Continue(()))
        })?;
        Ok(keep
            .iter()
            .filter_map(|l| serde_json::from_str::<AuditEvent>(l).ok())
            .collect())
    }

    // ── Approvals ─────────────────────────────────────────────────────────

    fn approval_path(&self, id: &str) -> Result<PathBuf> {
        validate_approval_id(id)?;
        let path = self.approvals_dir().join(format!("{id}.json"));
        ensure_under_dir(&self.approvals_dir(), &path)?;
        Ok(path)
    }

    fn write_approval(&self, rec: &ApprovalRecord) -> Result<()> {
        fs::create_dir_all(self.approvals_dir())?;
        let path = self.approval_path(&rec.id)?;
        crate::fs_atomic::write_private(&path, &serde_json::to_vec_pretty(rec)?)?;
        Ok(())
    }

    /// Load a single approval by id (`appr_…`).
    ///
    /// Rejects ids with path separators / `..` so callers cannot escape
    /// `$LOCUS_HOME/approvals/`.
    pub fn load_approval(&self, id: &str) -> Result<ApprovalRecord> {
        let path = self.approval_path(id)?;
        if !path.exists() {
            return Err(LocusError::msg(format!(
                "approval not found: {id} — no approval record with that id exists under $LOCUS_HOME/approvals; \
                 run `locus approve list` to see active approval ids"
            )));
        }
        let fix = format!(
            "inspect it with `cat {p}`, remove it with `rm {p}`, then re-run the tool call so a fresh approval is requested (`locus approve list`)",
            p = path.display()
        );
        let raw = fs::read_to_string(&path).map_err(|e| {
            LocusError::damaged_state("approval record", &path, Some(&e), None, &fix)
        })?;
        serde_json::from_str(&raw)
            .map_err(|e| LocusError::damaged_state("approval record", &path, None, Some(&e), &fix))
    }

    /// All approval records on disk (any status). Corrupt files are skipped.
    pub fn list_approvals(&self) -> Result<Vec<ApprovalRecord>> {
        Ok(list_approvals_in(&self.approvals_dir())?)
    }

    /// Pending tool calls blocked by `require_approval` (for `locus approve list`).
    ///
    /// Reads `$LOCUS_HOME/approvals/*.json` with `status=pending`, newest first.
    pub fn pending_approvals(&self) -> Result<Vec<ApprovalRecord>> {
        let mut pending: Vec<_> = self
            .list_approvals()?
            .into_iter()
            .filter(|r| r.status == ApprovalStatus::Pending)
            .collect();
        pending.sort_by_key(|b| std::cmp::Reverse(b.created_at));
        Ok(pending)
    }

    /// Create or reuse a pending approval for this tool call fingerprint.
    ///
    /// If a pending record already exists for the same tool + binding +
    /// args_digest, returns it (stable id across retries).
    ///
    /// On **new** pending records, optional desktop notification may fire when
    /// the user has opted in (`LOCUS_NOTIFY=1` or `[notify] enabled = true`).
    /// Default is silent — agents create many pending approvals.
    pub fn create_pending_approval(
        &self,
        tool: &str,
        binding: &str,
        args: &Value,
        session_id: &str,
        requester: &str,
    ) -> Result<ApprovalRecord> {
        let digest = args_digest(args);
        for rec in self.list_approvals()? {
            if rec.status == ApprovalStatus::Pending && rec.matches_call(tool, binding, &digest) {
                return Ok(rec);
            }
        }
        let rec = ApprovalRecord {
            id: mint_approval_id(),
            tool: tool.into(),
            binding: binding.into(),
            args_digest: digest,
            created_at: Utc::now(),
            status: ApprovalStatus::Pending,
            session_id: session_id.into(),
            requester: requester.into(),
            grants: Vec::new(),
            expires_at: None,
            granted_at: None,
        };
        self.write_approval(&rec)?;
        self.audit(
            "approval.pending",
            binding,
            Some(serde_json::json!({
                "id": rec.id,
                "tool": rec.tool,
                "args_digest": rec.args_digest,
                "session_id": rec.session_id,
                "requester": rec.requester,
                "status": "pending",
            })),
        )?;
        // Best-effort UX only — never surface notify errors to the agent path.
        crate::approval::try_notify_pending_approval(&rec);
        Ok(rec)
    }

    /// Whether the binding policy requires dual-control for this tool.
    pub fn tool_requires_dual_control(&self, binding_alias: &str, tool: &str) -> bool {
        self.load_binding(binding_alias)
            .map(|b| b.policy.requires_dual_control(tool))
            .unwrap_or(false)
    }

    /// Record a caller-controlled local advisory label.
    ///
    /// CLI, environment, Touch ID, and dashboard callers cannot establish
    /// human-principal authority. This method therefore never transitions a
    /// record to approved, regardless of the number of distinct strings.
    pub fn grant_approval(&self, id: &str, principal: &str) -> Result<ApprovalRecord> {
        self.require_local_control("record local approval assertion")?;
        validate_approval_id(id)?;
        let principal = principal.trim();
        if principal.is_empty() {
            return Err(LocusError::msg(
                "principal is required: the approval label is blank, so the record would not \
                 say who reviewed it — pass a name, for example \
                 `locus approve grant <id> --as <name>`",
            ));
        }
        // Principals become path/audit labels — constrain charset (no injection)
        validate_name_component("principal", principal)?;

        let mut rec = self.load_approval(id)?;
        if rec.status == ApprovalStatus::Denied {
            return Err(LocusError::msg(format!(
                "approval {id} was denied: a denied approval is final and cannot be granted — \
                 re-run the tool call to open a new request, then find it with `locus approve list`"
            )));
        }
        if rec.status == ApprovalStatus::Approved {
            return Err(LocusError::msg(format!(
                "approval {id} is already marked approved, so no further grant was recorded: this release \
                 records local advisory grants only and cannot verify an approval it did not record — \
                 inspect it with `locus approve status {id}`, or re-run the tool call to open a new request"
            )));
        }

        if rec.has_grant_from(principal) {
            return Err(LocusError::msg(format!(
                "local advisory label '{principal}' is already recorded for approval {id}; record a different label with `locus approve grant {id} --as <other-name>`, or check state with `locus approve list`"
            )));
        }

        let dual = self.tool_requires_dual_control(&rec.binding, &rec.tool);
        let required = crate::approval::required_grant_count(dual);
        let now = Utc::now();

        rec.grants.push(crate::approval::ApprovalGrant {
            principal: principal.into(),
            granted_at: now,
            authority: ApprovalAuthority::LocalAdvisory,
            envelope_id: None,
        });
        rec.status = ApprovalStatus::Pending;
        rec.granted_at = None;
        rec.expires_at = None;
        self.write_approval(&rec)?;
        self.audit(
            "approval.advisory",
            &rec.binding,
            Some(serde_json::json!({
                "id": rec.id,
                "tool": rec.tool,
                "args_digest": rec.args_digest,
                "principal_label": principal,
                "authority": ApprovalAuthority::LocalAdvisory.as_str(),
                "advisory_assertions": rec.grants.len(),
                "required_authoritative_grants": required,
                "dual_control": dual,
                "authoritative_path_enabled": false,
                "authority_blocker": crate::approval::EXTERNAL_APPROVAL_AUTHORITY_BLOCKER,
                "peer_authenticated_os_broker_required": true,
                "non_agent_issue_capability_required": true,
                "status": "pending",
            })),
        )?;
        if dual && rec.grants.len() == 1 {
            // Best-effort UX only: opt-in, rate-limited, async on macOS, and
            // explicitly non-authoritative. Delivery cannot affect the record.
            crate::approval::try_notify_partial_grant(&rec);
        }
        Ok(rec)
    }

    /// Mark approval denied (terminal).
    pub fn deny_approval(&self, id: &str) -> Result<ApprovalRecord> {
        self.require_local_control("deny approval")?;
        validate_approval_id(id)?;
        let mut rec = self.load_approval(id)?;
        rec.status = ApprovalStatus::Denied;
        rec.expires_at = None;
        rec.granted_at = None;
        // Keep grants history for audit forensics
        self.write_approval(&rec)?;
        self.audit(
            "approval.deny",
            &rec.binding,
            Some(serde_json::json!({
                "id": rec.id,
                "tool": rec.tool,
                "status": "denied",
                "grants": rec.grants.len(),
            })),
        )?;
        Ok(rec)
    }

    /// Find a still-valid approved grant matching tool + binding + args_digest.
    pub fn find_valid_grant(
        &self,
        tool: &str,
        binding: &str,
        args: &Value,
    ) -> Result<Option<ApprovalRecord>> {
        let digest = args_digest(args);
        for rec in self.list_approvals()? {
            if rec.is_valid_grant() && rec.matches_call(tool, binding, &digest) {
                return Ok(Some(rec));
            }
        }
        Ok(None)
    }

    /// Validate an explicit `approval_id` for a gated call.
    ///
    /// Requires independently verified external authority plus an unexpired,
    /// exact tool, binding, and argument fingerprint. This release ships no
    /// external verifier, so even an edited `status=approved` record is denied.
    pub fn check_approval_id(
        &self,
        id: &str,
        tool: &str,
        binding: &str,
        args: &Value,
    ) -> Result<ApprovalRecord> {
        validate_approval_id(id)?;
        let rec = self.load_approval(id)?;
        if !rec.is_valid_grant() {
            return Err(LocusError::msg(format!(
                "approval {id} is not a valid grant (status={}, expired={}); re-run the tool call to open a new request, then find it with `locus approve list`",
                rec.status.as_str(),
                rec.expires_at
                    .map(|e| (Utc::now() > e).to_string())
                    .unwrap_or_else(|| "n/a".into())
            )));
        }
        let digest = args_digest(args);
        if !rec.matches_call(tool, binding, &digest) {
            return Err(LocusError::msg(format!(
                "approval {id} does not match this call (tool/binding/args_digest); a grant covers exactly one call, so re-run the tool call to open a new request and find it with `locus approve list`"
            )));
        }
        Ok(rec)
    }

    /// Health snapshot for the approvals directory (doctor / ops).
    ///
    /// Never includes raw tool args — counts and status only.
    pub fn approvals_health(&self) -> Result<ApprovalsHealth> {
        let dir = self.approvals_dir();
        let exists = dir.exists();
        let mut pending = 0usize;
        let mut approved = 0usize;
        let mut untrusted_approved = 0usize;
        let mut denied = 0usize;
        let mut expired_grants = 0usize;
        let mut corrupt = 0usize;
        let mut total = 0usize;
        let mut writable = false;

        if exists {
            writable = dir_is_writable(&dir);

            for (_path, raw) in crate::fs_scan::list_files_text(&dir, "json").unwrap_or_default() {
                total += 1;
                let raw = match raw {
                    Ok(r) => r,
                    Err(_) => {
                        corrupt += 1;
                        continue;
                    }
                };
                match serde_json::from_str::<ApprovalRecord>(&raw) {
                    Ok(rec) => match rec.status {
                        ApprovalStatus::Pending => pending += 1,
                        ApprovalStatus::Denied => denied += 1,
                        ApprovalStatus::Approved => {
                            if rec.is_valid_grant() {
                                approved += 1;
                            } else if rec.is_expired_authenticated_grant() {
                                expired_grants += 1;
                            } else {
                                untrusted_approved += 1;
                            }
                        }
                    },
                    Err(_) => corrupt += 1,
                }
            }
        }

        Ok(ApprovalsHealth {
            dir: dir.display().to_string(),
            exists,
            writable: if exists { writable } else { false },
            total,
            pending,
            approved_valid: approved,
            untrusted_approved,
            expired_grants,
            denied,
            corrupt,
            approval_authority: "local_advisory".into(),
            authoritative_path_enabled: crate::approval::external_approval_authority_enabled(),
            ok: exists && writable && corrupt == 0 && untrusted_approved == 0,
        })
    }

    pub fn workspace_for(&self, cwd: &Path) -> Result<Option<(PathBuf, WorkspaceConfig)>> {
        find_workspace(cwd)
    }
}

/// One finished audit event as a JSON line (no trailing newline): timestamp
/// plus the sanitized op/binding/detail fields.
/// Build one audit record. `source` marks a record the authority broker wrote
/// on behalf of a non-control (executor) caller; direct and control writes
/// carry no marker.
pub(crate) fn audit_event_line(
    op: &str,
    binding: &str,
    detail: Option<serde_json::Value>,
    source: Option<&str>,
) -> String {
    let mut record = serde_json::json!({
        "ts": crate::time::now_rfc3339(),
        "op": op,
        "binding": binding,
        "detail": detail.map(sanitize_audit_value),
    });
    if let Some(source) = source {
        record["source"] = source.into();
    }
    record.to_string()
}

/// Append one audit line to `audit/events.jsonl` under `home`: create the
/// file if needed, flock it, terminate a partial trailing line, then write.
/// Returns the still-locked open file so the caller chooses when to fsync —
/// `Store::audit` fsyncs inline, while the authority broker fsyncs after it
/// has answered the append request.
pub(crate) fn append_audit_line(home: &Path, line: &str) -> Result<fs::File> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let path = audit_events_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    f.lock()?;
    let len = f.metadata()?.len();
    if len > 0 {
        f.seek(SeekFrom::Start(len - 1))?;
        let mut tail = [0u8; 1];
        f.read_exact(&mut tail)?;
        if tail[0] != b'\n' {
            f.write_all(b"\n")?;
        }
    }
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(f)
}

/// An appended audit file and its [`file_identity`].
type PendingAuditSync = (fs::File, Option<(u64, u64)>);

/// One-slot handoff to the fsync worker behind [`Store::audit_deferred`].
/// `pending` is a file whose sync has not started yet, with its identity.
#[derive(Default)]
struct AuditSyncSlot {
    pending: Mutex<Option<PendingAuditSync>>,
    ready: std::sync::Condvar,
}

impl AuditSyncSlot {
    fn pending(&self) -> std::sync::MutexGuard<'_, Option<PendingAuditSync>> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Worker loop. An fsync blocks every concurrent append to the same file
    /// for its whole duration (about 4 ms for a macOS full flush), so syncing
    /// after each line makes a burst of requests pay one fsync per request
    /// even though none of them calls it. After a sync the worker therefore
    /// rests for four times as long as that sync took, capped at
    /// [`AUDIT_SYNC_MAX_REST`]: at most a fifth of the time is spent holding
    /// appends up. The file stays in the slot while the worker rests, so
    /// appends that arrive meanwhile share its sync. A request after an idle
    /// period is still synced at once.
    fn run(&self) -> ! {
        let mut rest_until = std::time::Instant::now();
        loop {
            let mut pending = self.pending();
            while pending.is_none() {
                pending = self
                    .ready
                    .wait(pending)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            drop(pending);
            std::thread::sleep(rest_until.saturating_duration_since(std::time::Instant::now()));
            // Only this thread empties the slot, so the file is still there.
            let Some((file, _)) = self.pending().take() else {
                continue;
            };
            let started = std::time::Instant::now();
            let _ = file.sync_all();
            let finished = std::time::Instant::now();
            rest_until = finished + ((finished - started) * 4).min(AUDIT_SYNC_MAX_REST);
        }
    }
}

/// Longest the fsync worker rests between two syncs, and so (plus one sync)
/// the longest an appended audit line waits for its fsync during a burst.
const AUDIT_SYNC_MAX_REST: std::time::Duration = std::time::Duration::from_millis(25);

/// Process-wide fsync worker for [`Store::audit_deferred`], or `None` when
/// its thread could not be spawned (callers then sync inline).
fn audit_sync_slot() -> Option<&'static AuditSyncSlot> {
    static SLOT: OnceLock<Option<&'static AuditSyncSlot>> = OnceLock::new();
    *SLOT.get_or_init(|| {
        let slot: &'static AuditSyncSlot = Box::leak(Box::default());
        std::thread::Builder::new()
            .name("locus-audit-fsync".into())
            .spawn(move || slot.run())
            .ok()
            .map(|_| slot)
    })
}

/// Device and inode of an open file: two handles with the same identity are
/// flushed by one fsync. `None` where the platform has no cheap identity.
fn file_identity(file: &fs::File) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().ok()?;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        None
    }
}

/// Hand an appended audit file to the fsync worker. A sync that is still
/// pending for the same file starts after this append was written, so it
/// already covers it and no second fsync is issued. A pending sync for a
/// different file (rotation, another home), or no worker, syncs inline.
fn sync_or_defer(file: fs::File, slot: Option<&AuditSyncSlot>) -> std::io::Result<()> {
    let Some(slot) = slot else {
        return file.sync_all();
    };
    let identity = file_identity(&file);
    let mut pending = slot.pending();
    match &*pending {
        Some((_, queued)) if identity.is_some() && *queued == identity => Ok(()),
        Some(_) => {
            drop(pending);
            file.sync_all()
        }
        None => {
            *pending = Some((file, identity));
            slot.ready.notify_one();
            Ok(())
        }
    }
}

/// True when `s` carries a credential locator (`phm:`, `env:` or `test:`)
/// anywhere. The one rule behind the audit write-time sanitizer and the SIEM
/// export redactor.
pub(crate) fn contains_credential_locator(s: &str) -> bool {
    ["phm:", "env:", "test:"]
        .iter()
        .any(|prefix| s.contains(prefix))
}

fn sanitize_audit_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => serde_json::Value::Object(
            object
                .into_iter()
                .map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    if lower.contains("credential_ref") {
                        (key, serde_json::Value::String("<redacted>".into()))
                    } else {
                        (key, sanitize_audit_value(value))
                    }
                })
                .collect(),
        ),
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(sanitize_audit_value).collect())
        }
        serde_json::Value::String(value) if contains_credential_locator(&value) => {
            let source = if value.starts_with("phm:") {
                "phantom"
            } else if value.starts_with("env:") {
                "environment"
            } else {
                "unsupported"
            };
            serde_json::Value::String(format!("<redacted:{source}>"))
        }
        other => other,
    }
}

/// Sanitize a session file suffix to a single path component.
fn sanitize_session_suffix(suffix: &str) -> String {
    suffix
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether this process may create entries in `dir`.
///
/// Unix asks the kernel (`faccessat` with the effective ids) instead of
/// creating and unlinking a probe file, so a read-only diagnostic such as
/// `locus doctor` writes nothing and pays no create/unlink per run.
#[cfg(unix)]
fn dir_is_writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the whole call.
    let rc = unsafe {
        libc::faccessat(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::W_OK | libc::X_OK,
            libc::AT_EACCESS,
        )
    };
    rc == 0
}

/// Whether this process may create entries in `dir` (create-and-remove probe).
#[cfg(not(unix))]
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(".locus_write_probe");
    let writable = fs::write(&probe, b"ok").is_ok();
    let _ = fs::remove_file(&probe);
    writable
}

/// Ensure `path` resolves under `base` (no path traversal escapes).
fn ensure_under_dir(base: &Path, path: &Path) -> Result<()> {
    ensure_under_dir_labeled(base, path, "store")
}

/// Ensure `path` resolves under `base`, reporting `label` in refusal errors.
pub(crate) fn ensure_under_dir_labeled(base: &Path, path: &Path, label: &str) -> Result<()> {
    let refused = || {
        LocusError::msg(format!(
            "refusing path outside {label}: {} resolves outside {} (a `..` component or a \
             symlink points elsewhere) — Locus only reads and writes inside its own store; \
             use a plain name without `/` or `..`, and inspect links with `ls -la {}`",
            path.display(),
            base.display(),
            base.display()
        ))
    };
    // Lexical check: no parent components after join
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(refused());
    }
    // Compare canonical prefixes. Canonicalizing is itself the existence
    // probe (NotFound = absent), so no separate stat per path. The base side
    // (a store dir under the canonical home) is memoized per process: a
    // same-spelling recreate yields the same canonical path, and a mid-
    // process symlink swap is caught anyway by the *path-side* canonicalize
    // failing the cached-prefix test — refusal, never a wrong-account read.
    let Some(base_c) = canonical_base(base)? else {
        return Ok(());
    };
    if let Some(path_c) = canonicalize_if_exists(path)? {
        if !path_c.starts_with(&base_c) {
            return Err(refused());
        }
    } else if let Some(parent) = path.parent() {
        // Resolve the parent (when present) against base instead.
        if let Some(parent_c) = canonicalize_if_exists(parent)? {
            if !parent_c.starts_with(&base_c) {
                return Err(refused());
            }
        }
    }
    Ok(())
}

/// `canonicalize_if_exists` for the *base* side of [`ensure_under_dir_labeled`],
/// memoized per process. Bases are store dirs (`bindings`, `sessions`,
/// `approvals`, ...) under the canonical home — a bounded set — and every
/// path check still canonicalizes the file side, so an injected symlink is
/// refused by the cached-prefix comparison rather than followed.
fn canonical_base(base: &Path) -> Result<Option<PathBuf>> {
    static CACHE: OnceLock<Mutex<std::collections::HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(base) {
        return Ok(Some(hit.clone()));
    }
    let resolved = canonicalize_if_exists(base)?;
    if let Some(c) = &resolved {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(base.to_path_buf(), c.clone());
    }
    Ok(resolved)
}

/// `fs::canonicalize`, mapping NotFound to `None` (replaces `exists()` +
/// `canonicalize`, which stat the same path twice).
fn canonicalize_if_exists(path: &Path) -> Result<Option<PathBuf>> {
    match fs::canonicalize(path) {
        Ok(p) => Ok(Some(p)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Doctor / ops view of `$LOCUS_HOME/approvals`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ApprovalsHealth {
    pub dir: String,
    pub exists: bool,
    pub writable: bool,
    pub total: usize,
    pub pending: usize,
    pub approved_valid: usize,
    /// Approved-looking files that lack independently verified authority.
    pub untrusted_approved: usize,
    pub expired_grants: usize,
    pub denied: usize,
    pub corrupt: usize,
    pub approval_authority: String,
    pub authoritative_path_enabled: bool,
    /// True when dir exists, is writable, and has no corrupt records.
    pub ok: bool,
}

/// One line from `$LOCUS_HOME/audit/events.jsonl`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AuditEvent {
    pub ts: String,
    pub op: String,
    pub binding: String,
    #[serde(default)]
    pub detail: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CredentialRefMigration {
    pub alias: String,
    pub migrated: usize,
    pub written: bool,
    #[serde(default)]
    pub audit_pending: bool,
    #[serde(default)]
    pub recovery_pending: bool,
    #[serde(default)]
    pub recovered: bool,
}

fn binding_unreadable_error(label: &str, cause: &std::io::Error) -> LocusError {
    let safe = crate::recovery::alias_or_placeholder(label);
    let reason = cause.kind().to_string();
    LocusError::msg(format!(
        "binding '{label}' is unreadable: could not read `$LOCUS_HOME/bindings/{safe}.toml` ({reason}; fail closed) — \
         restore access with `chmod 600 \"$LOCUS_HOME/bindings/{safe}.toml\"` (home defaults to ~/.locus), or diagnose with `locus doctor`"
    ))
}

fn parse_binding_safely(raw: &str, label: &str) -> Result<Binding> {
    let safe = crate::recovery::alias_or_placeholder(label);
    Binding::parse_toml(raw).map_err(|_| {
        // Name the line for a syntax error, but never the toml error text: it
        // quotes the offending source line, which may hold a credential ref.
        let at = match raw.parse::<toml::Table>() {
            Err(e) => match e.span() {
                Some(span) => format!(
                    "TOML syntax error on line {}",
                    raw[..span.start.min(raw.len())].matches('\n').count() + 1
                ),
                None => "TOML syntax error".to_string(),
            },
            Ok(_) => "TOML is valid but its tables or fields are not a binding".to_string(),
        };
        LocusError::msg(format!(
            "binding '{label}' is malformed: {at}, and Locus fails closed rather than dropping scope rules — \
             run `locus doctor` to diagnose, fix `$LOCUS_HOME/bindings/{safe}.toml`, or recreate it with `locus binding add {safe} --force`"
        ))
    })
}

fn validate_loaded_binding(binding: &Binding, label: &str) -> Result<()> {
    let safe = crate::recovery::alias_or_placeholder(label);
    // Checked before `validate` below so the failure names the policy field
    // instead of the catch-all credential message. Policy errors echo only
    // policy values, never a credential ref, so they are safe to print.
    binding.validate_policy().map_err(|e| {
        LocusError::msg(format!(
            "binding '{label}' has {e} (fail closed) — \
             edit `$LOCUS_HOME/bindings/{safe}.toml` and verify with `locus doctor`"
        ))
    })?;
    if binding.providers.is_empty() {
        return Err(LocusError::msg(format!(
            "binding '{label}' declares no providers (fail closed) — add a `[[binding.providers]]` \
             table to `$LOCUS_HOME/bindings/{safe}.toml`, or recreate it with \
             `locus binding add {safe} --force`"
        )));
    }
    if binding
        .providers
        .iter()
        .any(|p| crate::credential::migrate_legacy_phantom_ref(&p.credential_ref).is_some())
    {
        return Err(LocusError::msg(format!(
            "binding '{label}' uses legacy bare Phantom names; run `locus binding migrate-credential-refs {safe} --write`"
        )));
    }
    binding.validate().map_err(|_| {
        LocusError::msg(format!(
            "binding '{label}' has invalid credential configuration: bindings require explicit `env:VAR` or `phm:NAME` pointers — \
             edit `$LOCUS_HOME/bindings/{safe}.toml` or run `locus binding migrate-credential-refs {safe} --write` (verify with `locus doctor`)"
        ))
    })
}

/// Result of [`Store::engagement_init`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EngagementInitResult {
    pub alias: String,
    pub tenant: String,
    pub binding_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readme_path: Option<PathBuf>,
    pub credentials: Vec<CredentialMetadata>,
}

/// Result of [`Store::renew_active`].
#[derive(Debug, Clone)]
pub struct RenewOutcome {
    pub session: Session,
    pub previous_expires_at: DateTime<Utc>,
    /// `pinned_at + policy.max_session_lifetime`: no renew goes past this.
    pub lifetime_ends_at: DateTime<Utc>,
    /// `max_ttl` or `max_session_lifetime`: which bound set the new expiry.
    pub capped_by: &'static str,
}

/// Binding identity checks shared by [`Store::renew_active`] and its plan:
/// renew never crosses a binding id or fingerprint change.
pub fn renew_identity_check(store: &Store, session: &Session, binding: &Binding) -> Result<()> {
    if binding.id != session.binding_id
        || session.binding_fp.as_deref() != Some(binding_fingerprint(binding).as_str())
    {
        return Err(LocusError::BindingAuthorityMismatch(format!(
            "binding '{}' changed since it was pinned; renew refused",
            session.binding_alias
        )));
    }
    for (alias, fp) in session.namespaces.iter().zip(session.namespace_fps.iter()) {
        let b = store.load_binding(alias)?;
        if &binding_fingerprint(&b) != fp {
            return Err(LocusError::BindingAuthorityMismatch(format!(
                "namespace binding '{alias}' changed since it was pinned; renew refused"
            )));
        }
    }
    Ok(())
}

/// Pure renew arithmetic shared by [`Store::renew_active`] and its dry-run
/// plan: `(new_expiry, lifetime_ends_at, capped_by)`, or the refusal when
/// renew is disabled, the lifetime bound is reached, or the pin would not
/// extend by at least 1m. No broker, no capability, no writes.
pub fn renew_bounds(
    session: &Session,
    binding: &Binding,
) -> Result<(DateTime<Utc>, DateTime<Utc>, &'static str)> {
    let Some(lifetime_raw) = binding.policy.max_session_lifetime.as_deref() else {
        return Err(LocusError::msg(format!(
            "renew is disabled for '{}': set policy.max_session_lifetime on the binding \
                 (e.g. \"24h\") to allow self-renew, or re-pin with `locus enter {}`",
            binding.alias, binding.alias
        )));
    };
    let lifetime = parse_ttl(lifetime_raw)?;
    let max_ttl = binding
        .policy
        .max_ttl
        .as_deref()
        .map(parse_ttl)
        .transpose()?
        .unwrap_or_else(|| Duration::hours(8));
    let now = Utc::now();
    let lifetime_ends_at = session
        .pinned_at
        .checked_add_signed(lifetime)
        .ok_or_else(|| LocusError::msg("renew expiry out of range: policy.max_ttl or max_session_lifetime is too large; set a smaller value such as `8h` in the binding (`locus binding show <alias>`)"))?;
    if now >= lifetime_ends_at {
        return Err(LocusError::msg(format!(
            "pin reached policy.max_session_lifetime ({lifetime_raw}) at {}; renew refused, \
                 human re-pin required (`locus enter {}`)",
            lifetime_ends_at.to_rfc3339(),
            binding.alias
        )));
    }
    let by_ttl = now
        .checked_add_signed(max_ttl)
        .ok_or_else(|| LocusError::msg("renew expiry out of range: policy.max_ttl or max_session_lifetime is too large; set a smaller value such as `8h` in the binding (`locus binding show <alias>`)"))?;
    let (new_expiry, capped_by) = if by_ttl <= lifetime_ends_at {
        (by_ttl, "max_ttl")
    } else {
        (lifetime_ends_at, "max_session_lifetime")
    };
    // Round down to whole seconds so the rfc3339 seal tuple is stable.
    let new_expiry = DateTime::<Utc>::from_timestamp(new_expiry.timestamp(), 0)
        .ok_or_else(|| LocusError::msg("renew expiry out of range: policy.max_ttl or max_session_lifetime is too large; set a smaller value such as `8h` in the binding (`locus binding show <alias>`)"))?;
    let min_extension = session
        .expires_at
        .checked_add_signed(Duration::minutes(1))
        .ok_or_else(|| LocusError::msg("renew expiry out of range: policy.max_ttl or max_session_lifetime is too large; set a smaller value such as `8h` in the binding (`locus binding show <alias>`)"))?;
    if new_expiry < min_extension {
        let why = if capped_by == "max_session_lifetime" {
            format!(
                "pin is at policy.max_session_lifetime ({lifetime_raw}, ends {}); human re-pin \
                     required (`locus enter {}`)",
                lifetime_ends_at.to_rfc3339(),
                binding.alias
            )
        } else {
            "pin is already at policy.max_ttl; renew again later".to_string()
        };
        return Err(LocusError::msg(format!(
            "renew would not extend the pin by at least 1m (expires {}): {why}; pin fresh with `locus enter <alias>` if it has expired",
            session.expires_at.to_rfc3339()
        )));
    }
    Ok((new_expiry, lifetime_ends_at, capped_by))
}

/// `LOCUS_SESSION_ID` when it selects a session: trimmed and non-empty.
/// `None` for unset or blank values, matching [`Store::resolve_active_session`].
pub fn env_selected_session_id() -> Option<String> {
    std::env::var("LOCUS_SESSION_ID")
        .ok()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

/// Whether `LOCUS_SESSION_ID` explicitly selects a session (CI mint /
/// delegated child), which replaces `active.json` in session resolution.
pub fn explicit_session_selected() -> bool {
    env_selected_session_id().is_some()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Whoami {
    pub session_id: String,
    pub binding_alias: String,
    pub binding_id: String,
    pub tenant: String,
    pub principal: Option<String>,
    pub providers: Vec<ProviderView>,
    pub expires_at: String,
    /// Seconds until expiry (0 when already expired). Additive field.
    #[serde(default)]
    pub expires_in_secs: i64,
    pub worker_home: String,
    pub seal_ok: bool,
    pub seal: String,
    pub authority: String,
    pub authority_anchor_ok: bool,
    pub backing_type: SessionBackingType,
    pub backing_path: String,
    #[serde(default)]
    pub frozen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_reason: Option<String>,
    #[serde(default = "default_mode_exclusive")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<String>,
}

fn default_mode_exclusive() -> String {
    "exclusive".into()
}

/// Result of [`Store::verify_runtime_for`] — continuous identity / drift check.
///
/// Never contains secret values. Safe for agent-facing heartbeats.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RuntimeDrift {
    pub pinned: bool,
    pub seal_ok: bool,
    #[serde(default)]
    pub authority_anchor_ok: bool,
    #[serde(default)]
    pub backing_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backing_type: Option<SessionBackingType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backing_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    pub binding_present: bool,
    pub binding_id_match: bool,
    pub tenant_match: bool,
    /// True when binding fingerprint (providers/scopes) still matches pin time.
    #[serde(default = "crate::config::default_true")]
    pub providers_match: bool,
    /// Session has been frozen after detected drift.
    #[serde(default)]
    pub frozen: bool,
    pub expired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_id_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_id_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_file: Option<String>,
    pub providers: Vec<ProviderView>,
    /// Machine-readable issue tags (e.g. `invalid_seal`, `tenant_drift`, `providers_drift`).
    pub issues: Vec<String>,
    /// True only when pin is present, sealed, unexpired, unfrozen, and binding matches.
    pub ok: bool,
}

impl RuntimeDrift {
    /// Report an observed absence of a session without re-reading the active pin.
    pub fn unpinned() -> Self {
        Self {
            issues: vec!["not_pinned".into()],
            ..empty_runtime_drift()
        }
    }

    /// Degraded drift facts for a **wedged** active session — one whose file
    /// exists but cannot even be read/resolved (corrupt JSON, invalid backing,
    /// unavailable seal key). Doctor uses this to keep reporting (with a
    /// `stale_session` finding naming `locus leave --force`) instead of dying
    /// on the read error. Everything stays fail-closed: `ok` is false and no
    /// field claims a verified state.
    pub fn wedged(detail: &str) -> Self {
        RuntimeDrift {
            pinned: true,
            seal_ok: false,
            authority_anchor_ok: false,
            backing_ok: false,
            backing_type: None,
            backing_path: None,
            authority: None,
            binding_present: false,
            binding_id_match: false,
            tenant_match: false,
            providers_match: false,
            frozen: false,
            expired: false,
            session_id: None,
            binding_alias: None,
            binding_id_session: None,
            binding_id_file: None,
            tenant_session: None,
            tenant_file: None,
            providers: Vec::new(),
            issues: vec![
                "stale_session".into(),
                format!("session_unreadable: {detail}"),
            ],
            ok: false,
        }
    }
}

/// MCP multi-tenant grant record at rest (`mcp-grants/<grant_id>.json`).
///
/// Carries the seal-key HMAC of the bearer token (`token_seal`) — never the
/// secret itself, never credentials, never an executor capability.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct McpGrant {
    /// Record schema version (currently 1).
    pub v: u32,
    /// Public grant id (16 lowercase hex chars) — safe for audits and lists.
    pub grant_id: String,
    /// Seal-key HMAC over `mcp-grant:<grant_id>:<secret>`.
    pub token_seal: String,
    /// Backing sealed session id (ci-backed, delegated, TTL-capped).
    pub session_id: String,
    pub binding_alias: String,
    pub tenant: String,
    pub created_at: String,
    pub expires_at: chrono::DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub revoked: bool,
}

impl McpGrant {
    pub fn is_expired(&self) -> bool {
        self.expires_at <= Utc::now()
    }
}

/// Failure of [`Store::verify_mcp_grant_token`]. `Invalid` is deliberately
/// uniform; `Expired` is only produced after the token HMAC verified.
#[derive(Debug, Clone)]
pub enum McpGrantAuthError {
    Invalid {
        /// Present only when the token parsed (safe to audit — public id).
        grant_id: Option<String>,
        /// True only when the token parsed AND the grant is definitively dead:
        /// the record is missing/unreadable-as-a-grant (post-revoke deletion)
        /// or the MAC verified against a record marked `revoked`. NEVER set on
        /// a MAC mismatch — a forged token naming a live grant must not be
        /// able to trigger session/worker sweeps for that grant. The external
        /// error body stays uniform regardless.
        grant_dead: bool,
    },
    Expired {
        grant: Box<McpGrant>,
    },
}

/// Grant ids are 16 lowercase hex chars — path-safe by construction.
pub fn is_safe_mcp_grant_id(id: &str) -> bool {
    crate::seal::is_lower_hex_of_len(id, 16)
}

/// Parse `lmt_<grant_id>.<secret>` without any store access. Charset-strict
/// so a hostile token can never influence a filesystem path.
pub fn parse_mcp_grant_token(token: &str) -> Option<(&str, &str)> {
    let rest = token.trim().strip_prefix("lmt_")?;
    let (grant_id, secret) = rest.split_once('.')?;
    if !is_safe_mcp_grant_id(grant_id) {
        return None;
    }
    if !crate::seal::is_lower_hex_of_len(secret, 64) {
        return None;
    }
    Some((grant_id, secret))
}

/// Outcome of a forced session teardown ([`Store::force_leave`]).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ForceLeaveOutcome {
    /// True when an `active.json` existed and was removed.
    pub cleared: bool,
    pub session_id: Option<String>,
    pub binding_alias: Option<String>,
    /// Best-effort classification of why the session was wedged
    /// (e.g. `invalid_seal`, `anchor_unavailable`, `unreadable_session`);
    /// empty when the session was healthy.
    pub diagnosis: Vec<String>,
}

/// All-false baseline drift record (shared by active + per-session paths).
fn empty_runtime_drift() -> RuntimeDrift {
    RuntimeDrift {
        pinned: false,
        seal_ok: false,
        authority_anchor_ok: false,
        backing_ok: false,
        backing_type: None,
        backing_path: None,
        authority: None,
        binding_present: false,
        binding_id_match: false,
        tenant_match: false,
        providers_match: true,
        frozen: false,
        expired: false,
        session_id: None,
        binding_alias: None,
        binding_id_session: None,
        binding_id_file: None,
        tenant_session: None,
        tenant_file: None,
        providers: Vec::new(),
        issues: Vec::new(),
        ok: false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProviderView {
    pub provider: String,
    pub account: String,
    pub credential: CredentialMetadata,
    pub project_ref: Option<String>,
    pub team_id: Option<String>,
    pub account_id: Option<String>,
    pub read_only: Option<bool>,
    pub orgs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<String>,
}

impl From<&ProviderBinding> for ProviderView {
    fn from(provider: &ProviderBinding) -> Self {
        Self {
            provider: provider.provider.clone(),
            account: provider.account.clone(),
            credential: credential_metadata(&provider.credential_ref),
            project_ref: provider.scope.project_ref.clone(),
            team_id: provider.scope.team_id.clone(),
            account_id: provider.scope.account_id.clone(),
            read_only: provider.scope.read_only,
            orgs: provider.scope.orgs.clone(),
            repos: provider.scope.repos.clone(),
        }
    }
}

/// Which `.locus.toml` `autopin suggest --apply` may write.
///
/// The root is the git toplevel of `cwd`, or `cwd` itself outside a repo.
/// The nearest `.locus.toml` is used only when it lives inside that root.
/// When the nearest one is above the root (a parent shared by other repos),
/// apply refuses rather than writing it or creating a new file at the root:
/// a new file would shadow the parent's policy (for example `require_pin`)
/// for this repo, so the operator has to make that choice by hand.
fn apply_target(cwd: &Path) -> Result<PathBuf> {
    let root = git_toplevel(cwd)?.unwrap_or_else(|| cwd.to_path_buf());
    let root_c = fs::canonicalize(&root)?;
    if !fs::canonicalize(cwd)?.starts_with(&root_c) {
        return Err(LocusError::msg(
            "git toplevel does not contain the current directory (GIT_WORK_TREE or \
             `core.worktree` points at another checkout); refusing to write .locus.toml there. \
             Run `cd \"$(git rev-parse --show-toplevel)\"` and re-run \
             `locus autopin suggest --apply`, or set the default by hand with \
             `locus workspace --default <alias>`",
        ));
    }
    match find_workspace(cwd)? {
        None => Ok(root.join(".locus.toml")),
        Some((path, _)) => {
            let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let dir_c = fs::canonicalize(&dir).unwrap_or(dir);
            if dir_c.starts_with(&root_c) {
                Ok(path)
            } else {
                Err(LocusError::msg(format!(
                    "nearest .locus.toml is {}, outside this repo ({}); refusing to change a \
                     shared parent policy. Create {} by hand to scope a default to this repo; \
                     nothing was written",
                    path.display(),
                    root.display(),
                    root.join(".locus.toml").display()
                )))
            }
        }
    }
}

/// `git rev-parse` ran but named no usable repo root.
const GIT_TOPLEVEL_EMPTY_MSG: &str = "cannot locate the repo root: `git rev-parse \
--show-toplevel` returned an empty path (detached or unusual worktree layout) — cd into a \
normal worktree, or create .locus.toml by hand";

/// The repo root `git` printed is not valid UTF-8 (non-unix).
#[cfg_attr(unix, allow(dead_code))]
const GIT_TOPLEVEL_NON_UTF8_MSG: &str = "cannot locate the repo root: `git rev-parse \
--show-toplevel` returned a path that is not valid UTF-8 — cd into the repo under a UTF-8 \
name, or create .locus.toml by hand";

fn git_toplevel(cwd: &Path) -> Result<Option<PathBuf>> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()?;
    if !out.status.success() {
        return Ok(None);
    }
    // Git appends one line ending. Whitespace (even a newline) can be part
    // of a Unix directory name, so trim() would silently select another path.
    let path = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
    #[cfg(windows)]
    let path = path.strip_suffix(b"\r").unwrap_or(path);
    if path.is_empty() {
        return Err(LocusError::msg(GIT_TOPLEVEL_EMPTY_MSG));
    }
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(path.to_vec()))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(
        std::str::from_utf8(path).map_err(|_| LocusError::msg(GIT_TOPLEVEL_NON_UTF8_MSG))?,
    );
    Ok(Some(path))
}

/// `bindings/` under `home` — free function so read-only observers resolve
/// the layout without opening (initializing) a `Store`.
pub fn bindings_dir(home: &Path) -> PathBuf {
    home.join("bindings")
}

/// `workspaces/` under `home`.
pub fn workspaces_dir(home: &Path) -> PathBuf {
    home.join("workspaces")
}

/// `approvals/` under `home`.
pub fn approvals_dir(home: &Path) -> PathBuf {
    home.join("approvals")
}

/// `engagements/` under `home`.
pub fn engagements_dir(home: &Path) -> PathBuf {
    home.join("engagements")
}

/// `archives/` under `home`.
pub fn archives_dir(home: &Path) -> PathBuf {
    home.join("archives")
}

/// `sessions/` under `home`.
pub fn sessions_dir(home: &Path) -> PathBuf {
    home.join("sessions")
}

/// `workers/` under `home` — per-session worker homes.
pub fn workers_dir(home: &Path) -> PathBuf {
    home.join("workers")
}

/// `audit/` under `home`.
pub fn audit_dir(home: &Path) -> PathBuf {
    home.join("audit")
}

/// `budgets/` under `home` — per-session call counters.
pub fn budgets_dir(home: &Path) -> PathBuf {
    home.join("budgets")
}

/// `daemon.key` under `home` — free function so init / dry-run gating checks
/// resolve the seal-key path without opening (initializing) a `Store`.
pub fn seal_key_path(home: &Path) -> PathBuf {
    home.join("daemon.key")
}

/// `audit/events.jsonl` under `home` — free function so read-only observers
/// resolve the log without opening (initializing) a `Store`.
pub fn audit_events_path(home: &Path) -> PathBuf {
    audit_dir(home).join("events.jsonl")
}

/// Stream parsed [`AuditEvent`] records from `path`, skipping blank and
/// corrupt lines. Returns `Ok(None)` when `path` does not exist; otherwise
/// calls `visit(position, event)` with the 1-based parsed record index and
/// stops early on [`std::ops::ControlFlow::Break`], returning `Ok(Some(parsed))`.
pub fn scan_audit_events(
    path: &Path,
    mut visit: impl FnMut(usize, AuditEvent) -> std::ops::ControlFlow<()>,
) -> std::io::Result<Option<usize>> {
    for_each_audit_line(path, |parsed, line| {
        match serde_json::from_str::<AuditEvent>(line) {
            Ok(event) => Some(visit(parsed, event)),
            Err(_) => None,
        }
    })
}

/// [`scan_audit_events`] for observers that classify by `op` and only need
/// the full record for a few lines: `visit(position, op, line)` gets the
/// borrowed `op` and the raw trimmed line, and no `detail` tree is built.
/// A line counts as parsed under exactly the same rule as the full scan
/// (valid JSON object with string `ts`, `op`, `binding`; any `detail`), so
/// positions are identical; callers parse `line` as [`AuditEvent`] when they
/// need the rest. This is the large-log fast path: a full parse allocates a
/// JSON tree per line, which dominates a 200k-event scan.
pub fn scan_audit_ops(
    path: &Path,
    mut visit: impl FnMut(usize, &str, &str) -> std::ops::ControlFlow<()>,
) -> std::io::Result<Option<usize>> {
    for_each_audit_line(path, |parsed, line| {
        match serde_json::from_str::<AuditLineLight>(line) {
            Ok(light) => Some(visit(parsed, &light.op, line)),
            Err(_) => None,
        }
    })
}

/// Borrowed audit-line shape for the light scans ([`scan_audit_ops`],
/// [`Store::read_audit_events_light`], [`Store::tail_audit_events`]): parses a
/// line under the same validity rule as [`AuditEvent`] (string `ts`, `op`,
/// `binding`; any `detail`) without building the `detail` JSON tree.
#[derive(serde::Deserialize)]
struct AuditLineLight<'a> {
    #[serde(borrow)]
    #[allow(dead_code)]
    ts: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    op: std::borrow::Cow<'a, str>,
    #[serde(borrow)]
    binding: std::borrow::Cow<'a, str>,
    #[serde(default)]
    #[allow(dead_code)]
    detail: Option<serde::de::IgnoredAny>,
}

/// Shared line loop: one reused buffer, blank lines skipped, `each` returns
/// `None` for a corrupt line (not counted) or `Some(flow)` for a parsed one
/// (`parsed` is the 1-based count including this line).
fn for_each_audit_line(
    path: &Path,
    mut each: impl FnMut(usize, &str) -> Option<std::ops::ControlFlow<()>>,
) -> std::io::Result<Option<usize>> {
    use std::io::BufRead as _;
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
    let mut buf = String::new();
    let mut parsed = 0usize;
    loop {
        buf.clear();
        if reader.read_line(&mut buf)? == 0 {
            break;
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(flow) = each(parsed + 1, trimmed) {
            parsed += 1;
            if flow.is_break() {
                break;
            }
        }
    }
    Ok(Some(parsed))
}

/// Read all valid [`ApprovalRecord`] files under `dir`, sorted by file name.
/// Returns an empty list if `dir` does not exist; skips corrupt/unreadable entries.
pub fn list_approvals_in(dir: &Path) -> std::io::Result<Vec<ApprovalRecord>> {
    let mut out = Vec::new();
    for (_path, raw) in crate::fs_scan::list_files_text(dir, "json")? {
        let Ok(raw) = raw else { continue };
        if let Ok(rec) = serde_json::from_str::<ApprovalRecord>(&raw) {
            out.push(rec);
        }
    }
    Ok(out)
}

/// Resolve the user's home directory, honoring explicit `USERPROFILE` / `HOME`
/// environment overrides on Windows where `dirs::home_dir()` queries the OS
/// known-folder API and ignores process-level env overrides.
pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for key in ["USERPROFILE", "HOME"] {
            if let Some(h) = std::env::var_os(key).filter(|h| !h.is_empty()) {
                return Some(PathBuf::from(h));
            }
        }
    }
    dirs::home_dir()
}

/// Current working directory, `"."` when the platform cannot report it.
pub fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn locus_home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("LOCUS_HOME").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    let home = user_home_dir().ok_or_else(|| {
        LocusError::msg(
            "cannot find the Locus home: LOCUS_HOME is unset and this user has no home directory — \
             set one explicitly, e.g. `export LOCUS_HOME=/path/to/.locus`, then run `locus init`",
        )
    })?;
    Ok(home.join(".locus"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn containment_check_keeps_refusing_escapes_and_allows_missing_paths() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("base");
        let outside = d.path().join("outside");
        std::fs::create_dir_all(base.join("inner")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let check = |p: &std::path::Path| super::ensure_under_dir_labeled(&base, p, "store");

        // Existing path inside, and a not-yet-created file inside an existing dir.
        assert!(check(&base.join("inner")).is_ok());
        assert!(check(&base.join("inner/new.toml")).is_ok());
        // Missing base: nothing to compare against.
        assert!(super::ensure_under_dir_labeled(&d.path().join("nope"), &base, "store").is_ok());
        // Lexical traversal. The refusal names both paths, why, and a check.
        let err = check(&base.join("../outside")).unwrap_err().to_string();
        assert!(err.starts_with("refusing path outside store: "), "{err}");
        assert!(err.contains("resolves outside"), "{err}");
        assert!(
            err.contains(&format!("`ls -la {}`", base.display())),
            "{err}"
        );
        // A path (or only its parent) outside the base is refused.
        assert!(check(&outside).is_err());
        assert!(check(&outside.join("new.toml")).is_err());
        #[cfg(unix)]
        {
            // Symlink escape: existing target, missing leaf through it, and dangling.
            std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();
            assert!(check(&base.join("link")).is_err());
            assert!(check(&base.join("link/new.toml")).is_err());
            std::os::unix::fs::symlink(d.path().join("gone"), base.join("dangling")).unwrap();
            assert!(check(&base.join("dangling")).is_ok());
        }
    }

    #[test]
    fn terse_refusals_name_the_command_that_fixes_them() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let err = super::Store::open_existing(&home).unwrap_err().to_string();
        assert!(err.contains("`locus quickstart`"), "{err}");

        let s = super::Store::open(&home).unwrap();
        let err = s.load_binding("../x").unwrap_err().to_string();
        assert!(err.contains("`locus binding list`"), "{err}");

        let err = s
            .pin_namespaced_with_ttl(&["a".into(), "a".into()], d.path(), None, false, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--ns <alias1>,<alias2>"), "{err}");

        let err = s
            .engagement_init_preflight("acme", " ", d.path(), false, false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`--tenant <name>`"), "{err}");
    }

    #[test]
    fn git_toplevel_failures_say_how_to_write_the_policy_by_hand() {
        for msg in [
            super::GIT_TOPLEVEL_EMPTY_MSG,
            super::GIT_TOPLEVEL_NON_UTF8_MSG,
        ] {
            assert!(msg.contains("cannot locate the repo root"), "{msg}");
            assert!(msg.contains("`git rev-parse --show-toplevel`"), "{msg}");
            assert!(msg.contains("create .locus.toml by hand"), "{msg}");
        }
    }

    #[test]
    fn open_existing_never_creates_a_home_or_seal_key() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        assert!(super::Store::open_existing(&home).is_err());
        assert!(!home.exists(), "open_existing created the home");
        std::fs::create_dir(&home).unwrap();
        assert!(super::Store::open_existing(&home).is_err());
        assert!(
            !seal_key_path(&home).exists(),
            "open_existing minted a seal key"
        );
        assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);

        super::Store::open(&home).unwrap();
        let before: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        let s = super::Store::open_existing(&home).unwrap();
        assert_eq!(s.home(), std::fs::canonicalize(&home).unwrap());
        let after: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(before.len(), after.len());
    }

    #[cfg(unix)]
    #[test]
    fn open_existing_refuses_unsafe_seal_keys_and_never_mints() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        super::Store::open(&home).unwrap();
        // Errors name the key where it is read: under the canonical home.
        let key = seal_key_path(&std::fs::canonicalize(&home).unwrap());
        assert!(super::Store::open_existing(&home).is_ok());

        // Group/other readable key is refused.
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = super::Store::open_existing(&home).unwrap_err().to_string();
        assert!(err.contains("readable by group or others"), "{err}");
        assert!(
            err.contains(&format!("`chmod 600 {}`", key.display())),
            "{err}"
        );
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Symlinked key is refused even when the target is a valid key.
        let elsewhere = d.path().join("elsewhere.key");
        std::fs::rename(&key, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &key).unwrap();
        let err = super::Store::open_existing(&home).unwrap_err().to_string();
        assert!(err.contains("is a symlink"), "{err}");
        assert!(err.contains(&format!("`ls -l {}`", key.display())), "{err}");
        std::fs::remove_file(&key).unwrap();

        // Directory in place of the key is refused.
        std::fs::create_dir(&key).unwrap();
        let err = super::Store::open_existing(&home).unwrap_err().to_string();
        assert!(err.contains("is not a regular file"), "{err}");
        assert!(err.contains("`locus init`"), "{err}");
        std::fs::remove_dir(&key).unwrap();
        std::fs::rename(&elsewhere, &key).unwrap();

        // A key that vanishes after open_existing is never re-minted.
        let s = super::Store::open_existing(&home).unwrap();
        std::fs::remove_file(&key).unwrap();
        assert!(s.seal_key().is_err());
        let err = s.seal_key_existing().err().unwrap().to_string();
        assert!(err.contains("is missing"), "{err}");
        assert!(err.contains("`locus quickstart`"), "{err}");
        assert!(!key.exists(), "read-only store minted a seal key");
    }

    #[test]
    fn corrupt_seal_key_names_the_file_and_recovery_without_echoing_it() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        super::Store::open(&home).unwrap();
        let key = seal_key_path(&std::fs::canonicalize(&home).unwrap());
        // Not hex ('Q' must never be quoted back), then hex of the wrong length.
        for body in ["Q".repeat(64), "ab".repeat(8)] {
            crate::fs_atomic::write_private(&key, body.as_bytes()).unwrap();
            for err in [
                super::Store::open(&home).and_then(|s| s.seal_key()),
                super::Store::open_existing(&home).and_then(|s| s.seal_key()),
            ] {
                let err = err.err().unwrap().to_string();
                let p = key.display();
                assert!(
                    err.starts_with(&format!("seal key {p} is corrupt")),
                    "{err}"
                );
                assert!(err.contains(&format!("`mv {p} {p}.bad`")), "{err}");
                assert!(err.contains("`locus init`"), "{err}");
                assert!(err.contains("`locus enter <alias>`"), "{err}");
                assert!(!err.contains("'Q'") && !err.contains(&body), "{err}");
            }
        }
    }

    #[test]
    fn resolve_pin_matches_the_pin_refusals_without_writing() {
        let d = tempfile::tempdir().unwrap();
        let s = super::Store::open(d.path().join("home")).unwrap();
        let cwd = d.path().join("proj");
        std::fs::create_dir(&cwd).unwrap();
        let err = s
            .resolve_pin("ghost", &cwd, false, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ghost"), "{err}");
        assert!(!s.active_session_path().exists());
    }

    #[test]
    fn default_binding_writer_names_a_malformed_policy_and_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        let broken = "default_binding = \n";
        fs::write(&file, broken).unwrap();
        let binding = sample_binding("acme", "acme-corp", "proj_acme");
        let err = super::write_default_binding(&file, &binding)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(&format!(
                "workspace policy malformed at {}: ",
                file.display()
            )),
            "{err}"
        );
        assert!(err.contains("nothing was written"), "{err}");
        assert!(
            err.contains("`locus workspace --default <alias> --force`"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), broken);
    }

    #[test]
    fn autopin_apply_refuses_a_git_worktree_elsewhere_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, other) = (dir.path().join("repo"), dir.path().join("other"));
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&other).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "core.worktree", other.to_str().unwrap()]);
        let err = super::apply_target(&repo).unwrap_err().to_string();
        assert!(
            err.contains("git toplevel does not contain the current directory"),
            "{err}"
        );
        assert!(err.contains("`core.worktree`"), "{err}");
        assert!(
            err.contains("`locus autopin suggest --apply`")
                && err.contains("`locus workspace --default <alias>`"),
            "{err}"
        );
        assert!(!repo.join(".locus.toml").exists());
        assert!(!other.join(".locus.toml").exists());
    }

    #[test]
    fn default_binding_writer_rechecks_workspace_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        let policy = "allowed_bindings = [\"personal\"]\nrequire_pin = true\n";
        fs::write(&file, policy).unwrap();
        let binding = sample_binding("acme", "acme-corp", "proj_acme");
        let err = super::write_default_binding(&file, &binding).unwrap_err();
        assert!(matches!(
            err,
            crate::error::LocusError::BindingNotAllowed { .. }
        ));
        assert_eq!(fs::read_to_string(&file).unwrap(), policy);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn default_binding_syncs_parent_after_rename_and_reports_sync_failure() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".locus.toml");
        fs::write(&file, "default_binding = \"old\"\nrequire_pin = true\n").unwrap();
        let mut synced = false;
        let binding = sample_binding("acme", "acme-corp", "proj_acme");
        super::write_default_binding_with_sync(&file, &binding, |parent| {
            assert_eq!(parent, dir.path());
            let cfg = WorkspaceConfig::parse(&fs::read_to_string(&file)?).unwrap();
            assert_eq!(cfg.default_binding.as_deref(), Some("acme"));
            assert!(cfg.require_pin);
            assert_eq!(fs::read_dir(parent)?.count(), 1, "temp already renamed");
            crate::fs_atomic::sync_dir(parent)?;
            synced = true;
            Ok(())
        })
        .unwrap();
        assert!(synced, "rename must be followed by directory fsync");

        // The rename has happened if directory fsync fails. Surface the I/O
        // error instead of claiming that the update is durably committed.
        let binding = sample_binding("personal", "personal", "proj_personal");
        let err = super::write_default_binding_with_sync(&file, &binding, |_| {
            Err(std::io::Error::other("directory sync failed"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("directory sync failed"));
        let cfg = WorkspaceConfig::parse(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(cfg.default_binding.as_deref(), Some("personal"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn locus_toml_read_refuses_symlink_via_eloop() {
        let d = tempfile::tempdir().unwrap();
        let victim = d.path().join("victim.toml");
        std::fs::write(&victim, "secret = \"x\"\n").unwrap();
        let link = d.path().join(".locus.toml");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let err = super::read_locus_toml_nofollow(&link)
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "{err}");
        let binding = sample_binding("acme", "acme-corp", "proj_acme");
        let err = super::write_default_binding(&link, &binding)
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "secret = \"x\"\n"
        );
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_seal_key_names_the_file_and_the_chmod_fix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let key = Store::open(dir.path()).unwrap().seal_key_path();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o000)).unwrap();
        let result = Store::open(dir.path());
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        // Root reads a 0000 file; the assertion only applies when access fails.
        if let Err(err) = result {
            let err = err.to_string();
            let p = key.display();
            assert!(
                err.contains(&format!("seal key {p} could not be read")),
                "{err}"
            );
            assert!(err.contains(&format!("`chmod 600 {p}`")), "{err}");
            assert!(!err.contains("os error"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_bindings_dir_error_names_the_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let bindings = s.bindings_dir();
        fs::set_permissions(&bindings, fs::Permissions::from_mode(0o000)).unwrap();
        let result = s.list_bindings();
        fs::set_permissions(&bindings, fs::Permissions::from_mode(0o700)).unwrap();
        // Root reads anything; the assertion only applies when access fails.
        if let Err(err) = result {
            assert!(
                matches!(&err, LocusError::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied)
            );
            let err = err.to_string();
            assert!(err.contains(&bindings.display().to_string()), "{err}");
            assert!(!err.contains("os error"), "{err}");
        }
    }

    #[test]
    fn seal_key_is_read_once_and_never_re_minted() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let store = Store::open(&home).unwrap();
        let key = store.seal_key().unwrap();
        let key_path = seal_key_path(&home);

        // A vanished daemon.key used to silently re-mint a *different* key
        // (breaking every seal this store wrote). The cached key is the one
        // authority this store must keep using.
        std::fs::remove_file(&key_path).unwrap();
        let again = store.seal_key().unwrap();
        assert_eq!(again.to_hex(), key.to_hex());
        assert!(
            !key_path.exists(),
            "cached key must not write a new daemon.key"
        );

        // A clone shares the same cached key; a fresh store on that home
        // re-mints (documenting the boundary of the per-store cache).
        assert_eq!(store.clone().seal_key().unwrap().to_hex(), key.to_hex());
        let reopened = Store::open(&home).unwrap();
        let reminted = reopened.seal_key().unwrap();
        assert_ne!(reminted.to_hex(), key.to_hex());
        assert!(key_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn open_creates_fresh_home_0700() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("fresh").join("home");
        Store::open(&home).unwrap();
        let mode = fs::metadata(&home).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "fresh home must be 0700, got {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn open_tightens_existing_0755_home() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
        Store::open(&home).unwrap();
        let mode = fs::metadata(&home).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "existing home must be tightened, got {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn open_does_not_chmod_through_symlinked_home() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        Store::open(&link).unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o755,
            "symlink target must not be chmod'ed, got {mode:o}"
        );
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn locus_toml_read_refuses_non_regular_and_reports_absent() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(".locus.toml");
        assert!(super::read_locus_toml_nofollow(&dir).unwrap().is_none());
        std::fs::create_dir(&dir).unwrap();
        assert!(super::read_locus_toml_nofollow(&dir).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn tighten_fd_skips_symlinked_home_leaving_target_0755() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let euid = unsafe { libc::geteuid() };
        assert_eq!(tighten_home_fd(&link, euid).unwrap(), HomeTighten::Symlink);
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o755,
            "fd path must not chmod symlink target, got {mode:o}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tighten_fd_skips_home_owned_by_other_uid() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
        // Simulate another owner by passing an euid that does not match.
        let other = unsafe { libc::geteuid() }.wrapping_add(1);
        assert!(matches!(
            tighten_home_fd(&home, other).unwrap(),
            HomeTighten::OtherOwner(_)
        ));
        let mode = fs::metadata(&home).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o755,
            "other-owner home must not be chmod'ed, got {mode:o}"
        );
    }
    use super::*;
    use crate::binding::{BindingBody, Policy, ProviderBinding, Scope};
    use std::sync::{Mutex, MutexGuard};
    use tempfile::tempdir;

    /// Process-global env (`LOCUS_SESSION_ID`) must not race across parallel tests.
    static LOCUS_SESSION_ENV_LOCK: Mutex<()> = Mutex::new(());

    thread_local! {
        static HOLDING_SESSION_ENV_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Re-entrant (per-thread) guard for LOCUS_SESSION_ID mutations + reads.
    pub(super) struct SessionEnvLock {
        _guard: Option<MutexGuard<'static, ()>>,
    }

    impl SessionEnvLock {
        pub(super) fn acquire() -> Self {
            if HOLDING_SESSION_ENV_LOCK.with(|h| h.get()) {
                return Self { _guard: None };
            }
            let guard = LOCUS_SESSION_ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            HOLDING_SESSION_ENV_LOCK.with(|h| h.set(true));
            Self {
                _guard: Some(guard),
            }
        }
    }

    impl Drop for SessionEnvLock {
        fn drop(&mut self) {
            if self._guard.is_some() {
                HOLDING_SESSION_ENV_LOCK.with(|h| h.set(false));
            }
        }
    }

    pub(super) fn lock_session_env() -> SessionEnvLock {
        SessionEnvLock::acquire()
    }

    fn sample_binding(alias: &str, tenant: &str, project: &str) -> Binding {
        Binding::from_body(BindingBody {
            id: format!("bnd_{alias}"),
            alias: alias.into(),
            tenant: tenant.into(),
            principal: Some("mason".into()),
            description: Some(format!("{tenant} work")),
            policy: Policy {
                max_ttl: Some("1h".into()),
                ..Policy::default()
            },
            providers: vec![
                ProviderBinding {
                    provider: "supabase".into(),
                    account: format!("{alias}-db"),
                    credential_ref: format!("phm:SUPABASE_{}", alias.to_uppercase()),
                    scope: Scope {
                        project_ref: Some(project.into()),
                        read_only: Some(false),
                        ..Scope::default()
                    },
                    upstream: None,
                },
                ProviderBinding {
                    provider: "github".into(),
                    account: format!("{alias}-gh"),
                    credential_ref: format!("phm:GH_{}", alias.to_uppercase()),
                    scope: Scope {
                        orgs: vec![tenant.into()],
                        ..Scope::default()
                    },
                    upstream: None,
                },
            ],
        })
    }

    #[test]
    fn isolation_pin_switches_providers() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "proj_acme"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "proj_me"))
            .unwrap();

        let s1 = store
            .pin("acme", dir.path(), Some("test".into()), false)
            .unwrap();
        assert_eq!(s1.tenant, "acme-corp");
        let w1 = store.whoami().unwrap();
        assert_eq!(w1.binding_alias, "acme");
        assert_eq!(
            w1.providers
                .iter()
                .find(|p| p.provider == "supabase")
                .unwrap()
                .project_ref
                .as_deref(),
            Some("proj_acme")
        );
        // Agent-facing view reports resolved availability and source metadata,
        // never credential refs. Phantom refs are unavailable until a scoped
        // credential bridge exists.
        for p in &w1.providers {
            assert!(!p.credential.present);
            assert_eq!(p.credential.source, "phantom");
        }
        assert!(!serde_json::to_string(&w1)
            .unwrap()
            .contains("SUPABASE_ACME"));

        let s2 = store
            .pin("personal", dir.path(), Some("test".into()), false)
            .unwrap();
        assert_eq!(s2.tenant, "personal");
        let w2 = store.whoami().unwrap();
        assert_eq!(w2.binding_alias, "personal");
        for p in &w2.providers {
            assert!(!p.credential.present);
            assert_eq!(p.credential.source, "phantom");
        }
        let w2_json = serde_json::to_string(&w2).unwrap();
        assert!(!w2_json.contains("GH_TOKEN_PERSONAL"));
        assert!(!w2_json.contains("credential_ref"));
        // Acme project must not be visible
        assert!(w2
            .providers
            .iter()
            .all(|p| p.project_ref.as_deref() != Some("proj_acme")));
    }

    #[test]
    fn whoami_credential_presence_tracks_environment_resolution() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "whoami_credential_presence_tracks_environment_resolution",
        ) {
            return;
        }
        const VAR: &str = "LOCUS_TEST_WHOAMI_CREDENTIAL";
        std::env::remove_var(VAR);

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut binding = sample_binding("whoami_env", "tenant", "project");
        binding.providers[0].credential_ref = format!("env:{VAR}");
        store.save_binding(&binding).unwrap();
        store
            .pin("whoami_env", dir.path(), Some("test".into()), false)
            .unwrap();

        let unavailable = store.whoami().unwrap();
        assert!(!unavailable.providers[0].credential.present);
        assert_eq!(unavailable.providers[0].credential.source, "environment");
        assert!(
            !store.check_drift_and_freeze().unwrap().providers[0]
                .credential
                .present
        );

        std::env::set_var(VAR, "whoami-test-value");
        let available = store.whoami().unwrap();
        let drift_available = store.check_drift_and_freeze().unwrap();
        std::env::remove_var(VAR);
        assert!(available.providers[0].credential.present);
        assert!(drift_available.providers[0].credential.present);
        assert!(!store.whoami().unwrap().providers[0].credential.present);
        assert!(
            !store.check_drift_and_freeze().unwrap().providers[0]
                .credential
                .present
        );
        assert!(!serde_json::to_string(&available)
            .unwrap()
            .contains("whoami-test-value"));
    }

    #[test]
    fn workspace_allowlist_blocks() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();

        let project = dir.path().join("client-acme");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(".locus.toml"),
            r#"
version = 1
default_binding = "acme"
allowed_bindings = ["acme"]
"#,
        )
        .unwrap();

        store.pin("acme", &project, None, false).unwrap();
        let err = store.pin("personal", &project, None, false).unwrap_err();
        assert!(matches!(err, LocusError::BindingNotAllowed { .. }));
        // force overrides
        store.pin("personal", &project, None, true).unwrap();

        // Only the forced pin's audit record carries the override marker.
        let log = fs::read_to_string(audit_events_path(store.home())).unwrap();
        let pins: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|event: &serde_json::Value| event["op"] == "session.pin")
            .collect();
        let overrides: Vec<_> = pins
            .iter()
            .map(|event| {
                (
                    event["binding"].as_str().unwrap(),
                    event["detail"].get("workspace_override").cloned(),
                )
            })
            .collect();
        assert_eq!(
            overrides,
            [("acme", None), ("personal", Some(serde_json::json!(true)))]
        );
    }

    #[test]
    fn malformed_workspace_blocks_explicit_and_forced_pin() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let project = dir.path().join("client-acme");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(".locus.toml"), "allowed_bindings = [").unwrap();

        for force in [false, true] {
            let err = store.pin("acme", &project, None, force).unwrap_err();
            assert!(err.to_string().contains("workspace policy malformed"));
            assert!(store.active_session().unwrap().is_none());
        }
    }

    #[test]
    fn wrong_typed_workspace_blocks_pin() {
        // Valid TOML, wrong field types: as malformed as broken syntax — the
        // discovery error must still refuse the pin instead of falling back
        // to a permissive default config.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let project = dir.path().join("client-acme");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(".locus.toml"),
            "allowed_bindings = \"acme\"\nrequire_pin = \"yes\"\n",
        )
        .unwrap();

        for force in [false, true] {
            let err = store.pin("acme", &project, None, force).unwrap_err();
            assert!(err.to_string().contains("workspace policy malformed"));
            assert!(store.active_session().unwrap().is_none());
        }
    }

    #[test]
    fn load_binding_rejects_unrecognized_policy_default() {
        // A typo'd policy.default parses as TOML but must fail closed at load
        // — evaluation alone denying is not enough to surface the mistake.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::write(
            store.bindings_dir().join("typo.toml"),
            r#"
[binding]
id = "bnd_typo"
alias = "typo"
tenant = "acme-corp"

[binding.policy]
default = "denny"

[[binding.providers]]
provider = "github"
account = "acme-corp"
credential_ref = "env:GH_TOKEN"
"#,
        )
        .unwrap();

        let err = store.load_binding("typo").unwrap_err().to_string();
        assert!(err.contains("policy.default"), "{err}");
        assert!(err.contains("denny"), "{err}");
    }

    #[test]
    fn load_binding_rejects_raw_credential_ref_from_disk() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let path = store.bindings_dir().join("raw.toml");
        fs::write(
            path,
            r#"
[binding]
id = "bnd_raw"
alias = "raw"
tenant = "raw-tenant"

[[binding.providers]]
provider = "github"
account = "raw-account"
credential_ref = "ghp_RAW_TOKEN_CANARY"
"#,
        )
        .unwrap();

        let err = store.load_binding("raw").unwrap_err().to_string();
        assert!(err.contains("invalid credential configuration"));
        assert!(!err.contains("ghp_RAW_TOKEN_CANARY"));
    }

    #[test]
    fn legacy_bare_refs_are_actionable_and_migrate_only_explicitly() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let path = store.bindings_dir().join("legacy.toml");
        fs::write(
            &path,
            r#"
[binding]
id = "bnd_legacy"
alias = "legacy"
tenant = "legacy-tenant"

[[binding.providers]]
provider = "github"
account = "legacy-account"
credential_ref = "LEGACY_PHANTOM_CANARY"
"#,
        )
        .unwrap();

        let list_error = store.list_bindings().unwrap_err().to_string();
        assert!(list_error.contains("migrate-credential-refs legacy --write"));
        assert!(!list_error.contains("LEGACY_PHANTOM_CANARY"));

        let dry_run = store
            .migrate_legacy_credential_refs("legacy", false)
            .unwrap();
        assert_eq!(dry_run.migrated, 1);
        assert!(!dry_run.written);
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("credential_ref = \"LEGACY_PHANTOM_CANARY\""));

        let written = store
            .migrate_legacy_credential_refs("legacy", true)
            .unwrap();
        assert_eq!(written.migrated, 1);
        assert!(written.written);
        let migrated = store.load_binding("legacy").unwrap();
        assert_eq!(
            migrated.providers[0].credential_ref,
            "phm:LEGACY_PHANTOM_CANARY"
        );

        let audit = fs::read_to_string(store.audit_path()).unwrap();
        assert!(!audit.contains("LEGACY_PHANTOM_CANARY"));
        assert!(audit.contains("binding.credential_refs_migrated"));
    }

    #[test]
    fn unsafe_legacy_ref_never_echoes_and_cannot_auto_migrate() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::write(
            store.bindings_dir().join("unsafe.toml"),
            r#"
[binding]
id = "bnd_unsafe"
alias = "unsafe"
tenant = "unsafe-tenant"

[[binding.providers]]
provider = "github"
account = "unsafe-account"
credential_ref = "ghp_UNSAFE/CANARY"
"#,
        )
        .unwrap();

        let error = store
            .migrate_legacy_credential_refs("unsafe", true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("edit it manually"));
        assert!(!error.contains("ghp_UNSAFE/CANARY"));
    }

    /// `scan_audit_ops` sees the same records at the same positions as
    /// `scan_audit_events` over blank, corrupt, CRLF and detail-less lines,
    /// and stops early the same way.
    #[test]
    fn scan_audit_ops_matches_full_scan() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let log = concat!(
            "{\"ts\":\"t1\",\"op\":\"a.deny\",\"binding\":\"x\",\"detail\":{\"exit\":3}}\n",
            "\n",
            "not json\n",
            "{\"ts\":\"t2\",\"op\":\"b\",\"binding\":\"x\"}\r\n",
            "{\"ts\":\"t3\",\"op\":\"c\"}\n",
            "{\"ts\":\"t4\",\"op\":\"d\",\"binding\":\"y\",\"detail\":7}\n",
            "{\"ts\":\"t5\",\"op\":\"e\",\"binding\":\"y\",\"detail\":{\"bad\":}\n",
            "  {\"ts\":\"t6\",\"op\":\"f\",\"binding\":\"z\",\"detail\":null}",
        );
        fs::write(&path, log).unwrap();

        let mut full = Vec::new();
        let n_full = scan_audit_events(&path, |i, e| {
            full.push((i, e.op));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        let mut light = Vec::new();
        let n_light = scan_audit_ops(&path, |i, op, line| {
            assert!(serde_json::from_str::<AuditEvent>(line).is_ok(), "{line}");
            light.push((i, op.to_string()));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(n_full, Some(4));
        assert_eq!(n_full, n_light);
        assert_eq!(full, light);

        let stop = |i: usize| {
            if i == 2 {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        };
        assert_eq!(
            scan_audit_events(&path, |i, _| stop(i)).unwrap(),
            scan_audit_ops(&path, |i, _, _| stop(i)).unwrap()
        );
        assert_eq!(
            scan_audit_ops(&dir.path().join("missing.jsonl"), |_, _, _| {
                std::ops::ControlFlow::Continue(())
            })
            .unwrap(),
            None
        );
    }

    #[test]
    fn audit_redacts_locator_keys_and_values_recursively() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .audit(
                "probe",
                "safe",
                Some(serde_json::json!({
                    "credential_ref": "phm:AUDIT_LOCATOR_CANARY",
                    "nested": ["--ref=env:AUDIT_ENV_CANARY", {"value": "prefix test:AUDIT_TEST_CANARY"}],
                })),
            )
            .unwrap();
        let audit = fs::read_to_string(store.audit_path()).unwrap();
        for canary in [
            "AUDIT_LOCATOR_CANARY",
            "AUDIT_ENV_CANARY",
            "AUDIT_TEST_CANARY",
        ] {
            assert!(!audit.contains(canary));
        }
        assert!(audit.contains("<redacted>"));
    }

    #[test]
    fn audit_via_broker_falls_back_to_direct_write_without_a_broker() {
        // No broker owns this home: the append must land identically via the
        // direct path, and later events must still append after it.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .audit_via_broker("probe", "fallback", Some(serde_json::json!({"exit": 0})))
            .unwrap();
        store.audit("probe2", "direct", None).unwrap();
        let events = store.read_audit_events().unwrap();
        let ops: Vec<_> = events.iter().map(|event| event.op.as_str()).collect();
        assert!(ops.contains(&"probe"), "{ops:?}");
        assert!(ops.contains(&"probe2"), "{ops:?}");
        let event = events.iter().find(|event| event.op == "probe").unwrap();
        assert_eq!(event.binding, "fallback");
        assert_eq!(event.detail.as_ref().unwrap()["exit"], 0);
    }

    #[test]
    fn audit_deferred_appends_under_the_same_lock_and_stays_readable() {
        // Only the fsync is deferred — the line is appended under the audit
        // lock before returning, so it must read back identically to `audit`
        // and compose with later direct writes.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .audit_deferred("probe", "deferred", Some(serde_json::json!({"exit": 0})))
            .unwrap();
        store.audit("probe2", "direct", None).unwrap();
        let events = store.read_audit_events().unwrap();
        let ops: Vec<_> = events.iter().map(|event| event.op.as_str()).collect();
        assert_eq!(ops[..2], ["probe", "probe2"], "{ops:?}");
        let event = events.iter().find(|event| event.op == "probe").unwrap();
        assert_eq!(event.binding, "deferred");
        assert_eq!(event.detail.as_ref().unwrap()["exit"], 0);
    }

    #[cfg(unix)]
    #[test]
    fn audit_sync_coalesces_same_file_and_syncs_other_files_inline() {
        use std::os::fd::OwnedFd;

        // A pipe cannot be fsynced, so an error proves the caller attempted
        // the sync inline and `Ok` proves it did not. No worker drains this
        // slot, so the first file stays pending throughout.
        let (_reader, writer) = std::io::pipe().unwrap();
        let pipe = fs::File::from(OwnedFd::from(writer));
        let slot = AuditSyncSlot::default();

        // No worker at all: sync inline.
        assert!(sync_or_defer(pipe.try_clone().unwrap(), None).is_err());
        // Free slot: queued for the worker.
        sync_or_defer(pipe.try_clone().unwrap(), Some(&slot)).unwrap();
        // Same file already pending: its sync covers this append too.
        sync_or_defer(pipe.try_clone().unwrap(), Some(&slot)).unwrap();
        // A different file is not covered by the pending sync.
        let (_reader, other) = std::io::pipe().unwrap();
        assert!(sync_or_defer(fs::File::from(OwnedFd::from(other)), Some(&slot)).is_err());
        sync_or_defer(tempfile::tempfile().unwrap(), Some(&slot)).unwrap();
        assert_eq!(slot.pending().as_ref().unwrap().1, file_identity(&pipe));
    }

    #[test]
    fn audit_sync_worker_drains_the_slot() {
        let slot: &'static AuditSyncSlot = Box::leak(Box::default());
        std::thread::spawn(move || slot.run());
        for _ in 0..3 {
            sync_or_defer(tempfile::tempfile().unwrap(), Some(slot)).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while slot.pending().is_some() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker never took the file"
                );
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn light_audit_read_matches_full_read_counts_and_tail_detail() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..6 {
            store
                .audit("op", "b", Some(serde_json::json!({"n": i})))
                .unwrap();
        }
        // Corrupt, blank and detail-less lines are handled like the full read.
        let mut raw = fs::read_to_string(store.audit_path()).unwrap();
        raw.push_str("not json\n\n{\"ts\":\"t\",\"op\":\"x\"}\n");
        raw.push_str("{\"ts\":\"t\",\"op\":\"nodetail\",\"binding\":\"b\"}\n");
        fs::write(store.audit_path(), raw).unwrap();

        let full = store.read_audit_events().unwrap();
        let light = store.read_audit_events_light(2).unwrap();
        assert_eq!(full.len(), light.len());
        for (f, l) in full.iter().zip(&light) {
            assert_eq!((&f.ts, &f.op, &f.binding), (&l.ts, &l.op, &l.binding));
        }
        let split = full.len() - 2;
        assert!(light[..split].iter().all(|e| e.detail.is_none()));
        assert_eq!(full[split..], light[split..]);
    }

    #[test]
    fn scan_audit_tail_matches_full_read() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..7 {
            store
                .audit("op", "b", Some(serde_json::json!({"n": i})))
                .unwrap();
        }
        let mut raw = fs::read_to_string(store.audit_path()).unwrap();
        raw.push_str("not json\n\n{\"ts\":\"t\",\"op\":\"x\"}\n");
        fs::write(store.audit_path(), raw).unwrap();

        let full = store.read_audit_events().unwrap();
        for tail_n in [0, 3, 50] {
            let mut seen = Vec::new();
            let (total, tail) = store
                .scan_audit_tail(tail_n, |ts, op, b| {
                    seen.push((ts.to_string(), op.to_string(), b.to_string()));
                })
                .unwrap();
            assert_eq!(total, full.len());
            assert_eq!(seen.len(), full.len());
            assert_eq!(tail[..], full[full.len() - tail_n.min(full.len())..]);
        }
        let empty = Store::open(tempdir().unwrap().path()).unwrap();
        assert_eq!(empty.scan_audit_tail(5, |_, _, _| {}).unwrap().0, 0);
    }

    #[test]
    fn tail_audit_events_matches_filter_over_full_read() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for i in 0..12 {
            let op = if i % 3 == 0 { "scope_freeze" } else { "pin" };
            let binding = if i % 2 == 0 { "a" } else { "b" };
            store
                .audit(op, binding, Some(serde_json::json!({"n": i})))
                .unwrap();
        }
        let mut raw = fs::read_to_string(store.audit_path()).unwrap();
        raw.push_str("not json\n\n{\"ts\":\"t\",\"op\":\"x\"}\n");
        fs::write(store.audit_path(), raw).unwrap();

        let all = store.read_audit_events().unwrap();
        for (last, op, binding) in [
            (5, None, None),
            (50, None, None),
            (0, None, None),
            (3, Some("freeze"), None),
            (10, Some("pin"), Some("b")),
            (4, None, Some("a")),
            (4, Some("nomatch"), None),
        ] {
            assert_eq!(
                store.tail_audit_events(last, op, binding).unwrap(),
                crate::doctor::filter_audit_events(&all, last, op, binding),
                "last={last} op={op:?} binding={binding:?}"
            );
        }
        let empty = Store::open(tempdir().unwrap().path()).unwrap();
        assert!(empty.tail_audit_events(5, None, None).unwrap().is_empty());
    }

    #[test]
    fn scan_audit_ops_positions_and_validity_match_full_scan() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let raw = concat!(
            "{\"ts\":\"t\",\"op\":\"a.deny\",\"binding\":\"b\",\"detail\":{\"x\":[1,{\"y\":null}]}}\n",
            "not json\n",
            "\n",
            "{\"ts\":\"t\",\"op\":\"missing-binding\"}\n",
            "{\"ts\":1,\"op\":\"num-ts\",\"binding\":\"b\"}\n",
            "{\"ts\":\"t\",\"op\":\"esc\\u0041pe\",\"binding\":\"b\",\"detail\":null}\n",
            "  {\"ts\":\"t\",\"op\":\"padded\",\"binding\":\"b\"}  \n",
            "{\"ts\":\"t\",\"op\":\"trailing\",\"binding\":\"b\"} junk\n",
            "{\"ts\":\"t\",\"op\":\"last\",\"binding\":\"b\"}",
        );
        fs::write(&path, raw).unwrap();

        let mut full = Vec::new();
        let full_count = scan_audit_events(&path, |n, ev| {
            full.push((n, ev.op));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        let mut light = Vec::new();
        let light_count = scan_audit_ops(&path, |n, op, line| {
            // The raw line is the same record the full scan parsed.
            assert_eq!(serde_json::from_str::<AuditEvent>(line).unwrap().op, op);
            light.push((n, op.to_string()));
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(full, light);
        assert_eq!(full_count, light_count);
        assert_eq!(full_count, Some(4));
        assert_eq!(full[1].1, "escApe");

        // Early break reports the same count; a missing log is `None`.
        let broke = scan_audit_ops(&path, |n, _, _| {
            if n == 2 {
                std::ops::ControlFlow::Break(())
            } else {
                std::ops::ControlFlow::Continue(())
            }
        })
        .unwrap();
        assert_eq!(broke, Some(2));
        assert_eq!(
            scan_audit_ops(&dir.path().join("none"), |_, _, _| {
                std::ops::ControlFlow::Continue(())
            })
            .unwrap(),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn broken_workspace_link_blocks_pin_force_and_run() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("locus-home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(&project).unwrap();
        symlink("missing-policy.toml", project.join(".locus.toml")).unwrap();

        for force in [false, true] {
            let pin_error = store
                .pin("acme", &project, None, force)
                .unwrap_err()
                .to_string();
            assert!(pin_error.contains("broken or unreadable"));
            let run_error = store
                .create_run_session("acme", &project, None, force, false, "broken")
                .unwrap_err()
                .to_string();
            assert!(run_error.contains("broken or unreadable"));
        }
        assert!(store.active_session().unwrap().is_none());
    }

    #[test]
    fn leave_clears_pin() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        assert!(store.require_active().is_ok());
        store.leave().unwrap();
        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::NotPinned
        ));
    }

    #[test]
    fn seal_rejects_tamper() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // Tamper active session
        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.binding_id = "bnd_evil".into();
        fs::write(&path, serde_json::to_string(&s).unwrap()).unwrap();
        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::InvalidSeal
        ));
    }

    /// `check_pin` must report what `check_drift_and_freeze` + `whoami`
    /// reported, in every pin state `status` and `whoami` distinguish.
    #[test]
    fn check_pin_matches_drift_check_then_whoami() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut acme = sample_binding("acme", "acme-corp", "p1");
        store.save_binding(&acme).unwrap();

        // Unpinned.
        assert!(store.check_pin().unwrap().is_none());

        // Healthy pin: same identity as whoami, nothing frozen.
        let pinned = store.pin("acme", dir.path(), None, false).unwrap();
        let pin = store.check_pin().unwrap().unwrap();
        assert!(pin.seal_ok);
        assert!(!pin.session.frozen);
        let w = pin.whoami.unwrap();
        let expected = store.whoami().unwrap();
        assert_eq!(w.session_id, pinned.session_id);
        assert_eq!(w.session_id, expected.session_id);
        assert_eq!(w.binding_alias, expected.binding_alias);
        assert_eq!(w.seal, expected.seal);
        assert_eq!(w.providers.len(), expected.providers.len());
        assert!(!w.frozen);

        // Binding drift under the pin: frozen on disk and reported frozen,
        // with a freshly verifying seal and an audit event.
        acme.providers[0].scope.project_ref = Some("drifted".into());
        store.save_binding(&acme).unwrap();
        let pin = store.check_pin().unwrap().unwrap();
        assert!(pin.session.frozen);
        assert!(pin.seal_ok, "freeze reseals the pin");
        let w = pin.whoami.unwrap();
        assert!(w.frozen);
        assert_eq!(w.frozen_reason.as_deref(), Some("providers_drift"));
        assert!(store.active_session().unwrap().unwrap().frozen);
        let freezes = store
            .read_audit_events()
            .unwrap()
            .into_iter()
            .filter(|e| e.op == "session.freeze")
            .count();
        assert_eq!(freezes, 1);
        // A second pass does not freeze (or audit) again.
        assert!(store.check_pin().unwrap().unwrap().session.frozen);
        let freezes_after = store
            .read_audit_events()
            .unwrap()
            .into_iter()
            .filter(|e| e.op == "session.freeze")
            .count();
        assert_eq!(freezes_after, 1);

        // Tampered seal: not ok, whoami refuses, and nothing is rewritten.
        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.seal = "deadbeef".into();
        let tampered = serde_json::to_string(&s).unwrap();
        fs::write(&path, &tampered).unwrap();
        let pin = store.check_pin().unwrap().unwrap();
        assert!(!pin.seal_ok);
        assert!(matches!(pin.whoami, Err(LocusError::InvalidSeal)));
        assert!(matches!(store.whoami(), Err(LocusError::InvalidSeal)));
        assert_eq!(fs::read_to_string(&path).unwrap(), tampered);
    }

    #[test]
    fn force_leave_clears_invalid_seal_session() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        // Corrupt the seal deliberately — the production wedge.
        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.seal = "deadbeef".into();
        fs::write(&path, serde_json::to_string(&s).unwrap()).unwrap();

        // The control boundary used by normal `locus leave` fails closed.
        assert!(matches!(
            store.require_local_control("locus leave").unwrap_err(),
            LocusError::InvalidSeal
        ));

        // Recovery: force-leave tears the session state down anyway.
        let outcome = store.force_leave("test wedge", false).unwrap();
        assert!(outcome.cleared);
        assert_eq!(outcome.binding_alias.as_deref(), Some("acme"));
        assert!(outcome.diagnosis.iter().any(|d| d == "invalid_seal"));
        assert!(!store.active_session_path().exists());
        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::NotPinned
        ));

        // Audited as session.force_leave with the reason; nothing minted.
        let audit = fs::read_to_string(store.audit_path()).unwrap();
        assert!(audit.contains("session.force_leave"));
        assert!(audit.contains("test wedge"));
    }

    #[test]
    fn force_leave_clears_anchor_unavailable_session() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        // Supervisor-anchor wedge: the broker runtime is gone; any broker that
        // comes back re-anchors under a fresh epoch, so the pinned session's
        // authority generation can never validate again.
        fs::remove_dir_all(dir.path().join("runtime")).unwrap();

        // The broker endpoint is gone and no operator capability was ever
        // persisted for this home: no verifier remains, so teardown fails
        // closed until the operator explicitly acknowledges the degraded gate.
        let err = store.force_leave("supervisor gone", false).unwrap_err();
        assert!(err.to_string().contains("no verifier"), "err={err}");
        assert!(store.active_session_path().exists());

        // Normal leave fails closed on the unavailable/stale anchor (its
        // control path restarts a broker under a FRESH epoch, so the pinned
        // session's authority generation can never validate again).
        assert!(store.leave().is_err());
        assert!(store.active_session_path().exists());

        // That restarted live broker now authenticates the control capability
        // directly, so teardown proceeds without the acknowledgement flag.
        let outcome = store.force_leave("supervisor gone", false).unwrap();
        assert!(outcome.cleared);
        assert!(outcome
            .diagnosis
            .iter()
            .any(|d| d == "anchor_unavailable" || d == "anchor_mismatch"));
        assert!(!store.active_session_path().exists());
    }

    #[test]
    fn force_leave_without_matching_capability_fails() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // No broker was ever started for this home, so teardown authentication
        // falls back to the persisted operator capability — which deliberately
        // differs from this process's control capability.
        crate::authority_anchor::mint_persisted_control_capability(dir.path()).unwrap();
        fs::create_dir_all(dir.path().join("sessions")).unwrap();
        fs::write(store.active_session_path(), "{ wedged").unwrap();

        let err = store.force_leave("attempt", false).unwrap_err().to_string();
        assert!(err.contains("control capability"), "err={err}");
        // The no-verifier acknowledgement never overrides a verifier that is
        // present and disagrees.
        let err = store.force_leave("attempt", true).unwrap_err().to_string();
        assert!(err.contains("control capability"), "err={err}");
        // Fail closed: nothing was deleted.
        assert!(store.active_session_path().exists());
    }

    #[test]
    fn force_leave_without_session_is_noop() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Fresh home: no broker and no persisted capability, so the noop is
        // only reachable through the acknowledged-unverified posture.
        assert!(store.force_leave("nothing", false).is_err());
        let outcome = store.force_leave("nothing", true).unwrap();
        assert!(!outcome.cleared);
        assert!(outcome.session_id.is_none());
        assert!(outcome.diagnosis.is_empty());
    }

    #[test]
    fn force_leave_clears_unreadable_session_file() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        fs::write(store.active_session_path(), "{ not json").unwrap();

        // Even resolve fails on the corrupt file — the second production wedge.
        assert!(store.active_session().is_err());

        let outcome = store.force_leave("corrupt file", false).unwrap();
        assert!(outcome.cleared);
        assert!(outcome.diagnosis.iter().any(|d| d == "unreadable_session"));
        assert!(!store.active_session_path().exists());
    }

    #[test]
    fn normal_leave_still_works_after_force_leave_exists() {
        // Guard: the recovery hatch must not change the healthy-path contract.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let left = store.leave().unwrap();
        assert_eq!(left.map(|s| s.binding_alias).as_deref(), Some("acme"));
        assert!(!store.active_session_path().exists());
        let audit = fs::read_to_string(store.audit_path()).unwrap();
        assert!(audit.contains("session.leave"));
        assert!(!audit.contains("session.force_leave"));
    }

    /// The force-leave audit must record what actually happened: when the
    /// active.json removal fails, no success record may exist — only a
    /// `session.force_leave_failed` record, and the error is surfaced.
    #[cfg(unix)]
    #[test]
    fn force_leave_failed_removal_audits_failure_not_success() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let path = store.active_session_path();
        let sealed = fs::read(&path).unwrap();

        // Injection 1 (unprivileged only): a read-only sessions dir makes
        // remove_file(active.json) fail with a valid, parsed session.
        // CAP_DAC_OVERRIDE (root) ignores directory modes, so probe whether
        // the mode is actually enforced instead of assuming it.
        let sessions_dir = path.parent().unwrap().to_path_buf();
        let orig = fs::metadata(&sessions_dir).unwrap().permissions();
        fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o555)).unwrap();
        let probe = sessions_dir.join(".perm-probe");
        let mode_enforced = fs::write(&probe, b"").is_err();
        let _ = fs::remove_file(&probe);
        let readonly_result =
            mode_enforced.then(|| store.force_leave("wedge under readonly dir", false));
        fs::set_permissions(&sessions_dir, orig).unwrap();
        if let Some(result) = readonly_result {
            assert!(result.is_err(), "removal failure must surface as an error");
            assert!(path.exists());
            let audit = fs::read_to_string(store.audit_path()).unwrap();
            assert!(audit.contains("session.force_leave_failed"));
            assert!(!audit.contains("session.force_leave\""));
        }

        // Injection 2 (always, privilege-independent): active.json replaced by
        // a non-empty directory. unlink(2) on a directory fails for root too.
        let _ = fs::remove_file(&path);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("wedge"), b"x").unwrap();
        let result = store.force_leave("wedge as directory", false);
        assert!(result.is_err(), "removal failure must surface as an error");
        assert!(path.exists());
        let audit = fs::read_to_string(store.audit_path()).unwrap();
        assert!(audit.contains("session.force_leave_failed"));
        assert!(audit.contains("wedge as directory"));
        // No success record: a successful audit serializes the op with an
        // immediately closing quote; only the `_failed` variant may appear.
        assert!(!audit.contains("session.force_leave\""));

        // The wedge is still recoverable once the obstruction is gone.
        fs::remove_dir_all(&path).unwrap();
        fs::write(&path, &sealed).unwrap();
        let outcome = store.force_leave("retry", false).unwrap();
        assert!(outcome.cleared);
        assert!(!path.exists());
        let audit = fs::read_to_string(store.audit_path()).unwrap();
        assert!(audit.contains("session.force_leave\""));
    }

    /// A forged `worker_home` using `..` traversal passes a naive
    /// component-prefix check (`<home>/workers/../victim` starts with
    /// `<home>/workers` component-wise) — the canonicalized containment
    /// check must refuse to delete it.
    #[test]
    fn force_leave_never_removes_worker_home_outside_workers_root() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let victim = dir.path().join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep.txt"), "keep").unwrap();

        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.worker_home = store
            .workers_dir()
            .join("..")
            .join("victim")
            .display()
            .to_string();
        fs::write(&path, serde_json::to_string(&s).unwrap()).unwrap();

        let outcome = store
            .force_leave("forged worker_home traversal", false)
            .unwrap();
        assert!(outcome.cleared);
        assert!(
            victim.join("keep.txt").exists(),
            "directory outside workers/ must survive force_leave"
        );
    }

    /// A symlink planted under `workers/` whose target lies outside the
    /// store must not be followed into a recursive delete.
    #[cfg(unix)]
    #[test]
    fn force_leave_never_follows_worker_home_symlink_escape() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let victim = dir.path().join("victim-symlink");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep.txt"), "keep").unwrap();

        let workers = store.workers_dir();
        fs::create_dir_all(&workers).unwrap();
        let link = workers.join("escape");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.worker_home = link.display().to_string();
        fs::write(&path, serde_json::to_string(&s).unwrap()).unwrap();

        let outcome = store.force_leave("symlinked worker_home", false).unwrap();
        assert!(outcome.cleared);
        assert!(
            victim.join("keep.txt").exists(),
            "symlink target outside workers/ must survive force_leave"
        );
    }

    /// Guard: the hardening must not break legitimate cleanup — a real
    /// worker home under workers/ is still removed on force_leave.
    #[test]
    fn force_leave_still_removes_legit_worker_home() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let wh = PathBuf::from(&session.worker_home);
        assert!(wh.exists(), "pin must create the worker home");

        let outcome = store.force_leave("normal teardown", false).unwrap();
        assert!(outcome.cleared);
        assert!(!wh.exists(), "worker home under workers/ must be removed");
    }

    #[test]
    fn verify_runtime_ok_when_pinned() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let d = store.verify_runtime().unwrap();
        assert!(d.ok);
        assert!(d.pinned);
        assert!(d.seal_ok);
        assert!(d.binding_id_match);
        assert!(d.tenant_match);
        assert!(!d.expired);
        assert!(d.issues.is_empty());
        assert_eq!(d.binding_alias.as_deref(), Some("acme"));
    }

    #[test]
    fn verify_runtime_detects_unpinned() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let d = store.verify_runtime().unwrap();
        assert!(!d.ok);
        assert!(!d.pinned);
        assert!(d.issues.iter().any(|i| i == "not_pinned"));
    }

    #[test]
    fn verify_runtime_detects_binding_id_drift() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        store.save_binding(&b).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        // Rewrite binding file with a different id (alias same)
        b.id = "bnd_mutated".into();
        store.save_binding(&b).unwrap();
        let d = store.verify_runtime().unwrap();
        assert!(!d.ok);
        assert!(d.pinned);
        assert!(d.seal_ok);
        assert!(!d.binding_id_match);
        assert!(d.issues.iter().any(|i| i == "binding_id_drift"));
    }

    #[test]
    fn approval_grant_flow() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use crate::approval::ApprovalStatus;
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.require_approval = vec!["*.delete*".into()];
        store.save_binding(&b).unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let args = json!({ "table": "users" });
        let gate = ApprovalGate {
            store: &store,
            session_id: &session.session_id,
            principal: Some("agent"),
        };

        // 1) First call creates pending, blocks
        let r1 = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!r1.ok);
        assert_eq!(
            r1.content.get("error").and_then(|v| v.as_str()),
            Some("requires_approval")
        );
        let approval_id = r1
            .content
            .get("approval_id")
            .and_then(|v| v.as_str())
            .expect("approval_id in response")
            .to_string();
        assert!(approval_id.starts_with("appr_"));

        let pending = store.pending_approvals().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, approval_id);
        assert_eq!(pending[0].status, ApprovalStatus::Pending);
        assert_eq!(pending[0].tool, "supabase.table.delete");
        assert_eq!(pending[0].binding, "acme");
        assert_eq!(pending[0].requester, "agent");
        assert!(!pending[0].args_digest.is_empty());

        // 2) Retry without grant reuses same id
        let r2 = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!r2.ok);
        assert_eq!(
            r2.content.get("approval_id").and_then(|v| v.as_str()),
            Some(approval_id.as_str())
        );
        assert_eq!(store.pending_approvals().unwrap().len(), 1);

        // 3) confirm=true without grant still blocks
        let r3 = call_tool_gated(
            &binding,
            "supabase.table.delete",
            &json!({ "table": "users", "confirm": true }),
            Some(gate),
        )
        .unwrap();
        assert!(!r3.ok);

        // 4) A caller-controlled principal label remains advisory.
        let granted = store.grant_approval(&approval_id, "alice").unwrap();
        assert_eq!(granted.status, ApprovalStatus::Pending);
        assert!(granted.expires_at.is_none());
        assert!(!granted.is_valid_grant());
        assert_eq!(granted.grants.len(), 1);
        assert_eq!(granted.grants[0].principal, "alice");
        assert_eq!(
            granted.grants[0].authority,
            ApprovalAuthority::LocalAdvisory
        );
        assert_eq!(store.pending_approvals().unwrap().len(), 1);

        // 5) Same args remain blocked.
        let r5 = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!r5.ok, "local advisory must not allow: {:?}", r5.content);
        assert_eq!(r5.content["authoritative_grants"], 0);

        // 6) Different args still need approval
        let r6 = call_tool_gated(
            &binding,
            "supabase.table.delete",
            &json!({ "table": "orders" }),
            Some(gate),
        )
        .unwrap();
        assert!(!r6.ok);
        let other_id = r6
            .content
            .get("approval_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        assert_ne!(other_id, approval_id);

        // 7) deny
        store.deny_approval(&other_id).unwrap();
        let denied = store.load_approval(&other_id).unwrap();
        assert_eq!(denied.status, ApprovalStatus::Denied);
        assert!(store.grant_approval(&other_id, "alice").is_err());

        // 8) confirm=true + approval_id path (new grant)
        let r8 = call_tool_gated(
            &binding,
            "supabase.table.delete",
            &json!({ "table": "payments" }),
            Some(gate),
        )
        .unwrap();
        let id8 = r8
            .content
            .get("approval_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        store.grant_approval(&id8, "alice").unwrap();
        let r8b = call_tool_gated(
            &binding,
            "supabase.table.delete",
            &json!({
                "table": "payments",
                "confirm": true,
                "approval_id": id8,
            }),
            Some(gate),
        )
        .unwrap();
        assert!(
            !r8b.ok,
            "approval_id path must remain blocked: {:?}",
            r8b.content
        );

        // Path traversal / unsafe approval ids must never touch the filesystem
        assert!(store.load_approval("../evil").is_err());
        assert!(store.grant_approval("appr/../../../x", "mason").is_err());
        assert!(store.load_approval("appr_foo.json").is_err());
    }

    #[test]
    fn approvals_health_reports_dir() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let h = store.approvals_health().unwrap();
        assert!(h.exists);
        assert!(h.writable);
        assert!(h.ok);
        assert_eq!(h.total, 0);
    }

    /// Doctor's approvals check is a pure read: it must not create (or leave)
    /// a probe file, and it must still notice a directory it cannot write.
    #[cfg(unix)]
    #[test]
    fn approvals_health_probes_writability_without_writing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let approvals = store.approvals_dir();
        let entries = || fs::read_dir(&approvals).unwrap().count();
        let mtime = || fs::metadata(&approvals).unwrap().modified().unwrap();
        let (before_entries, before_mtime) = (entries(), mtime());
        assert!(store.approvals_health().unwrap().writable);
        assert_eq!(entries(), before_entries);
        assert_eq!(mtime(), before_mtime, "health check modified the dir");

        fs::set_permissions(&approvals, fs::Permissions::from_mode(0o500)).unwrap();
        let h = store.approvals_health().unwrap();
        fs::set_permissions(&approvals, fs::Permissions::from_mode(0o700)).unwrap();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(!h.writable, "read-only approvals dir reported writable");
            assert!(!h.ok);
        }
        assert!(!dir_is_writable(&approvals.join("missing")));
    }

    #[test]
    fn dual_control_one_grant_insufficient() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use crate::approval::ApprovalStatus;
        use serde_json::json;

        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "dual_control_one_grant_insufficient",
        ) {
            return;
        }

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.require_approval = vec!["*.delete*".into()];
        b.policy.dual_control = vec!["*.delete*".into()];
        store.save_binding(&b).unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let args = json!({ "table": "users" });
        let gate = ApprovalGate {
            store: &store,
            session_id: &session.session_id,
            principal: Some("agent"),
        };

        let r = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!r.ok);
        assert_eq!(
            r.content.get("dual_control").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            r.content.get("required_grants").and_then(|v| v.as_u64()),
            Some(2)
        );
        let id = r
            .content
            .get("approval_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        let hint = r.content.get("hint").and_then(|v| v.as_str()).unwrap_or("");
        assert!(
            hint.contains("records local advisory evidence only")
                && hint.contains("requires 2 externally authenticated approvers"),
            "agent hint must distinguish advisory labels from authority: {hint}"
        );
        assert!(hint.contains(&id), "hint must include approval id: {hint}");

        // One grant → still pending (partial notify is opt-in; LOCUS_NOTIFY off stays silent)
        std::env::set_var("LOCUS_NOTIFY", "0");
        let partial = store.grant_approval(&id, "alice").unwrap();
        assert_eq!(partial.status, ApprovalStatus::Pending);
        assert_eq!(partial.grants.len(), 1);
        assert!(!partial.is_valid_grant());
        assert!(store
            .pending_approvals()
            .unwrap()
            .iter()
            .any(|p| p.id == id));

        // Tool still blocked
        let r2 = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!r2.ok);
        assert_eq!(
            r2.content.get("error").and_then(|v| v.as_str()),
            Some("requires_approval")
        );
        assert_eq!(r2.content.get("grants").and_then(|v| v.as_u64()), Some(1));
        let hint2 = r2
            .content
            .get("hint")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(
            hint2.contains("records local advisory evidence only")
                && hint2.contains("provider execution remains blocked"),
            "advisory dual-control hint: {hint2}"
        );
    }

    #[test]
    fn dual_control_two_local_labels_never_authorize() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use crate::approval::ApprovalStatus;
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.require_approval = vec!["*.delete*".into()];
        b.policy.dual_control = vec!["*.delete*".into()];
        store.save_binding(&b).unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let args = json!({ "table": "users" });
        let gate = ApprovalGate {
            store: &store,
            session_id: &session.session_id,
            principal: Some("agent"),
        };

        let r = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        let id = r
            .content
            .get("approval_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();

        store.grant_approval(&id, "alice").unwrap();
        let full = store.grant_approval(&id, "bob").unwrap();
        assert_eq!(full.status, ApprovalStatus::Pending);
        assert_eq!(full.grants.len(), 2);
        assert!(!full.is_valid_grant());
        assert!(full.has_grant_from("alice"));
        assert!(full.has_grant_from("bob"));
        assert_eq!(store.pending_approvals().unwrap().len(), 1);

        let blocked =
            call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(
            !blocked.ok,
            "two labels must not allow: {:?}",
            blocked.content
        );
        assert_eq!(blocked.content["authoritative_grants"], 0);
        assert_eq!(blocked.content["required_authoritative_grants"], 2);
    }

    #[test]
    fn dual_control_same_principal_cannot_grant_twice() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use crate::approval::ApprovalStatus;
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.require_approval = vec!["*.delete*".into()];
        b.policy.dual_control_all_approvals = true;
        store.save_binding(&b).unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let args = json!({ "table": "users" });
        let gate = ApprovalGate {
            store: &store,
            session_id: &session.session_id,
            principal: None,
        };

        let r = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        let id = r
            .content
            .get("approval_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();

        let first = store.grant_approval(&id, "alice").unwrap();
        assert_eq!(first.status, ApprovalStatus::Pending);
        assert_eq!(first.grants.len(), 1);

        let err = store.grant_approval(&id, "alice").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("already recorded"), "unexpected: {msg}");

        // Still only one grant
        let rec = store.load_approval(&id).unwrap();
        assert_eq!(rec.grants.len(), 1);
        assert_eq!(rec.status, ApprovalStatus::Pending);

        // Tool still blocked
        let r2 = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!r2.ok);
    }

    #[test]
    fn approval_expired_grant_blocks() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.require_approval = vec!["*.delete*".into()];
        store.save_binding(&b).unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let args = json!({ "table": "users" });
        let gate = ApprovalGate {
            store: &store,
            session_id: &session.session_id,
            principal: Some("agent"),
        };

        let r = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        let id = r
            .content
            .get("approval_id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        // Grant then force expires_at into the past
        let mut rec = store.grant_approval(&id, "alice").unwrap();
        rec.expires_at = Some(Utc::now() - Duration::seconds(5));
        let path = store.approvals_dir().join(format!("{id}.json"));
        fs::write(&path, serde_json::to_string_pretty(&rec).unwrap()).unwrap();

        let r2 = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!r2.ok);
        assert_eq!(
            r2.content.get("error").and_then(|v| v.as_str()),
            Some("requires_approval")
        );
    }

    #[test]
    fn forged_same_user_approval_json_and_spoofed_principals_fail_closed() {
        use crate::adapters::{call_tool_gated, ApprovalGate};
        use serde_json::json;

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut binding = sample_binding("acme", "acme-corp", "p1");
        binding.policy.require_approval = vec!["*.delete*".into()];
        binding.policy.dual_control = vec!["*.delete*".into()];
        store.save_binding(&binding).unwrap();
        let session = store.pin("acme", dir.path(), None, false).unwrap();
        let binding = store.load_binding("acme").unwrap();
        let args = json!({"table": "users", "project_ref": "p1"});
        let gate = ApprovalGate {
            store: &store,
            session_id: &session.session_id,
            principal: Some("agent"),
        };

        let first = call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        let id = first.content["approval_id"].as_str().unwrap().to_string();
        for label in ["agent", "company_ceo"] {
            let record = store.grant_approval(&id, label).unwrap();
            assert_eq!(record.status, ApprovalStatus::Pending);
            assert!(record.grants.iter().all(|grant| {
                grant.authority == ApprovalAuthority::LocalAdvisory && grant.envelope_id.is_none()
            }));
        }

        let mut forged = store.load_approval(&id).unwrap();
        forged.status = ApprovalStatus::Approved;
        forged.granted_at = Some(Utc::now());
        forged.expires_at = Some(Utc::now() + Duration::minutes(15));
        for (index, grant) in forged.grants.iter_mut().enumerate() {
            grant.authority = ApprovalAuthority::ExternalAuthenticated;
            grant.envelope_id = Some(format!("unsigned-same-user-{index}"));
        }
        fs::write(
            store.approvals_dir().join(format!("{id}.json")),
            serde_json::to_string_pretty(&forged).unwrap(),
        )
        .unwrap();

        assert!(!crate::approval::external_approval_authority_enabled());
        assert!(!store.load_approval(&id).unwrap().is_valid_grant());
        for _ in 0..2 {
            assert!(store
                .find_valid_grant("supabase.table.delete", "acme", &args)
                .unwrap()
                .is_none());
        }
        let blocked =
            call_tool_gated(&binding, "supabase.table.delete", &args, Some(gate)).unwrap();
        assert!(!blocked.ok);
        assert_eq!(blocked.content["authoritative_grants"], 0);

        let health = store.approvals_health().unwrap();
        assert_eq!(health.approved_valid, 0);
        assert_eq!(health.untrusted_approved, 1);
        assert_eq!(health.expired_grants, 0);
        assert_eq!(health.approval_authority, "local_advisory");
        assert!(!health.authoritative_path_enabled);
        assert!(!health.ok);

        assert!(!forged.matches_call("supabase.table.delete", "other", &args_digest(&args)));
        assert!(!forged.matches_call(
            "supabase.table.delete",
            "acme",
            &args_digest(&json!({"table": "payments", "project_ref": "p1"}))
        ));
    }

    /// Sequential stress: many pin/leave cycles must not leave a sticky pin
    /// or corrupt the seal key / active session path.
    #[test]
    fn pin_leave_stress_many_iterations() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();

        const N: usize = 64;
        for i in 0..N {
            let alias = if i % 2 == 0 { "acme" } else { "personal" };
            let s = store
                .pin(alias, dir.path(), Some(format!("stress-{i}")), false)
                .unwrap();
            assert_eq!(s.binding_alias, alias);
            let w = store.whoami().unwrap();
            assert_eq!(w.binding_alias, alias);
            assert!(w.seal_ok);
            store.require_active().unwrap();
            let left = store.leave().unwrap();
            assert!(left.is_some());
            assert!(matches!(
                store.require_active().unwrap_err(),
                LocusError::NotPinned
            ));
        }

        // Final pin still seals cleanly after stress
        store.pin("acme", dir.path(), None, false).unwrap();
        let d = store.verify_runtime().unwrap();
        assert!(d.ok);
        assert!(d.seal_ok);
    }

    /// After leave → re-pin, tampering the new active session still fails closed.
    #[test]
    fn invalid_seal_after_leave_repin_cycle() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();

        let s1 = store.pin("acme", dir.path(), None, false).unwrap();
        let s1_id = s1.session_id.clone();
        store.leave().unwrap();
        assert!(store.active_session().unwrap().is_none());

        let s2 = store.pin("personal", dir.path(), None, false).unwrap();
        assert_ne!(s2.session_id, s1_id, "re-pin must mint a new session id");
        store.require_active().unwrap();

        // Tamper seal on the post-repin active session
        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.seal = "deadbeef".into();
        fs::write(&path, serde_json::to_string(&s).unwrap()).unwrap();
        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::InvalidSeal
        ));

        // verify_runtime surfaces invalid_seal without panicking
        let d = store.verify_runtime().unwrap();
        assert!(!d.ok);
        assert!(d.pinned);
        assert!(!d.seal_ok);
        assert!(d.issues.iter().any(|i| i == "invalid_seal"));

        // Leave + re-pin recovers to a healthy pin
        store.leave().unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        assert!(store.verify_runtime().unwrap().ok);
    }

    #[test]
    fn resolved_pin_path_is_the_canonical_path_it_was_verified_against() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let resolved = store.resolve_active_session().unwrap().unwrap();
        let expected = fs::canonicalize(dir.path().join("sessions"))
            .unwrap()
            .join("active.json");
        assert_eq!(resolved.path, expected);
        assert_eq!(resolved.backing_type, SessionBackingType::Active);
        let backing = resolved.session.backing.as_ref().unwrap();
        assert_eq!(Path::new(&backing.canonical_path), expected);

        // The by-id lookup resolves to the same file and path.
        let by_id = store
            .load_session_by_id_resolved(&resolved.session.session_id)
            .unwrap()
            .unwrap();
        assert_eq!(by_id.path, expected);
        assert_eq!(by_id.session.session_id, resolved.session.session_id);
    }

    #[cfg(unix)]
    #[test]
    fn canonical_session_path_checks_parents_not_spelled_as_sessions() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let home = store.home().to_path_buf();
        let sessions = fs::canonicalize(store.sessions_dir()).unwrap();

        // Store-built spelling: no second realpath, same canonical answer.
        assert_eq!(
            store
                .canonical_session_path(&store.sessions_dir().join("active.json"))
                .unwrap(),
            sessions.join("active.json")
        );
        // A different spelling that still resolves to sessions/ is accepted.
        std::os::unix::fs::symlink(store.sessions_dir(), home.join("alias")).unwrap();
        assert_eq!(
            store
                .canonical_session_path(&home.join("alias").join("active.json"))
                .unwrap(),
            sessions.join("active.json")
        );
        // A parent outside sessions/ is refused, however it is spelled.
        fs::create_dir_all(home.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), home.join("decoy")).unwrap();
        for parent in [
            home.join("elsewhere"),
            home.join("decoy"),
            store.sessions_dir().join(".."),
        ] {
            assert!(matches!(
                store.canonical_session_path(&parent.join("active.json")),
                Err(LocusError::InvalidSeal)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn pin_does_not_write_through_a_symlink_at_active_json() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        // Plant active.json as a symlink to a file outside sessions/.
        let path = store.active_session_path();
        let outside = dir.path().join("outside.json");
        fs::copy(&path, &outside).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        let outside_before = fs::read(&outside).unwrap();

        store.pin("personal", dir.path(), None, false).unwrap();
        assert_eq!(fs::read(&outside).unwrap(), outside_before);
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(store.require_active().unwrap().binding_alias, "personal");
    }

    #[cfg(unix)]
    #[test]
    fn session_file_is_created_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let mode = fs::symlink_metadata(store.active_session_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "active.json must be owner-only: {mode:o}");
    }

    #[test]
    fn readable_hmac_key_cannot_rebind_live_broker_authority() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let path = store.active_session_path();
        let mut forged: Session =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        forged.tenant = "other-tenant".into();
        forged.worker_home = dir.path().join("aliased-worker").display().to_string();
        forged.reseal(&store.seal_key().unwrap());
        fs::write(&path, serde_json::to_vec(&forged).unwrap()).unwrap();

        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::AuthorityAnchorMismatch
        ));
        let runtime = store.verify_runtime().unwrap();
        assert!(!runtime.ok);
        assert!(runtime
            .issues
            .iter()
            .any(|issue| issue == "authority_anchor_mismatch"));
    }

    #[test]
    fn drift_check_does_not_mutate_broker_rejected_hmac_record() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let path = store.active_session_path();
        let mut forged: Session =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        forged.binding_alias = "missing-binding".into();
        forged.reseal(&store.seal_key().unwrap());
        let forged_bytes = serde_json::to_vec(&forged).unwrap();
        fs::write(&path, &forged_bytes).unwrap();

        let runtime = store.check_drift_and_freeze().unwrap();
        assert!(!runtime.authority_anchor_ok);
        assert!(runtime
            .issues
            .iter()
            .any(|issue| issue == "binding_missing"));
        assert!(!runtime.frozen);
        assert_eq!(fs::read(&path).unwrap(), forged_bytes);
    }

    #[test]
    fn leave_then_restored_record_cannot_resurrect_revoked_generation() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let path = store.active_session_path();
        let replay = fs::read(&path).unwrap();

        store.leave().unwrap();
        fs::write(&path, replay).unwrap();

        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::AuthorityAnchorMismatch
        ));
        assert!(!store.verify_runtime().unwrap().ok);
    }

    #[test]
    fn legacy_seal_downgrade_is_invalid_in_runtime_and_doctor_inputs() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let path = store.active_session_path();
        let mut downgraded: Session =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        downgraded.seal_version = 2;
        downgraded.seal = store.seal_key().unwrap().seal(&downgraded.material());
        fs::write(&path, serde_json::to_vec(&downgraded).unwrap()).unwrap();

        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::LegacySessionSeal
        ));
        let runtime = store.verify_runtime().unwrap();
        assert!(!runtime.seal_ok);
        assert!(runtime.issues.iter().any(|issue| issue == "invalid_seal"));
    }

    #[cfg(unix)]
    #[test]
    fn save_binding_never_writes_through_a_symlink() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::create_dir_all(store.bindings_dir()).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim.toml");
        // Dangling: the containment check alone lets it through.
        std::os::unix::fs::symlink(&victim, store.bindings_dir().join("acme.toml")).unwrap();

        let b = sample_binding("acme", "acme-corp", "p1");
        let err = store.save_binding(&b).unwrap_err().to_string();
        assert!(err.contains("symlink"), "{err}");
        assert!(err.contains("would land in the link's target"), "{err}");
        let link = store.bindings_dir().join("acme.toml");
        assert!(err.contains(&format!("`rm {}`", link.display())), "{err}");
        assert!(!victim.exists(), "nothing written outside the store");
        let err = store
            .create_binding_with_outcome(&b, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "{err}");
        assert!(!victim.exists());
    }

    #[test]
    fn workspace_template_replacement_preserves_the_previous_readers_snapshot() {
        use std::io::Read;
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut config = WorkspaceConfig {
            version: 1,
            default_binding: Some("personal".into()),
            ..Default::default()
        };
        let path = store.save_workspace_template("team", &config).unwrap();
        let mut reader = fs::File::open(&path).unwrap();
        config.default_binding = Some("team".into());
        store.save_workspace_template("team", &config).unwrap();

        let mut snapshot = String::new();
        reader.read_to_string(&mut snapshot).unwrap();
        assert_eq!(
            WorkspaceConfig::parse(&snapshot)
                .unwrap()
                .default_binding
                .as_deref(),
            Some("personal")
        );
        assert_eq!(
            WorkspaceConfig::parse(&fs::read_to_string(path).unwrap()).unwrap(),
            config
        );
    }

    #[test]
    fn open_on_an_unusable_home_names_the_path_and_a_fix() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        let home = file.join("lh");
        let Err(err) = Store::open(&home) else {
            panic!("a regular-file parent must fail");
        };
        let err = err.to_string();
        assert!(
            err.starts_with(&format!("cannot use Locus home {}: ", home.display())),
            "{err}"
        );
        assert!(err.contains("`export LOCUS_HOME="), "{err}");
        assert!(!err.contains("io: "), "{err}");
    }

    #[test]
    fn local_control_refusal_names_why_and_the_re_pin() {
        let err = local_control_required("renew").to_string();
        assert!(
            err.starts_with("renew requires an authenticated local-control session: "),
            "{err}"
        );
        assert!(err.contains("CI, run, or delegated session"), "{err}");
        assert!(
            err.contains("`locus leave --force`, then `locus enter <alias>`"),
            "{err}"
        );
    }

    #[test]
    fn create_binding_refuses_an_existing_alias_unless_replacing() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .create_binding_with_outcome(&sample_binding("acme", "acme-corp", "p1"), false)
            .unwrap();
        let err = store
            .create_binding_with_outcome(&sample_binding("acme", "other", "p2"), false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("already exists"), "{err}");
        assert!(err.contains("`locus binding show acme`"), "{err}");
        assert!(err.contains("`locus binding add acme --force`"), "{err}");
        assert_eq!(store.load_binding("acme").unwrap().tenant, "acme-corp");
        store
            .create_binding_with_outcome(&sample_binding("acme", "other", "p2"), true)
            .unwrap();
        assert_eq!(store.load_binding("acme").unwrap().tenant, "other");
    }

    #[test]
    fn create_binding_is_a_noop_when_existing_binding_matches() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let binding = sample_binding("acme", "acme-corp", "p1");
        let (path, changed) = store.create_binding_with_outcome(&binding, false).unwrap();
        assert!(changed);
        // Equivalent hand-edited TOML must retain its formatting and comments.
        let contents = format!("# retained comment\n{}", fs::read_to_string(&path).unwrap());
        fs::write(&path, &contents).unwrap();
        let before = fs::metadata(&path).unwrap().modified().unwrap();

        let (returned, changed) = store.create_binding_with_outcome(&binding, false).unwrap();

        assert!(!changed);
        assert_eq!(returned, path);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
    }

    #[test]
    fn binding_matches_is_true_only_for_an_equivalent_binding() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let binding = sample_binding("acme", "acme-corp", "p1");

        // Absent and different are not matches; only the same body is.
        assert!(!store.binding_matches(&binding).unwrap());
        store.save_binding(&binding).unwrap();
        assert!(store.binding_matches(&binding).unwrap());
        assert!(!store
            .binding_matches(&sample_binding("acme", "other", "p1"))
            .unwrap());
    }

    #[test]
    fn save_binding_rejects_empty_providers_and_bad_alias() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let empty = Binding::from_body(BindingBody {
            id: "bnd_e".into(),
            alias: "empty".into(),
            tenant: "t".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![],
        });
        assert!(store.save_binding(&empty).is_err());

        let bad_alias = Binding::from_body(BindingBody {
            id: "bnd_b".into(),
            alias: "not valid!".into(),
            tenant: "t".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: "a".into(),
                credential_ref: "phm:X".into(),
                scope: Scope::default(),
                upstream: None,
            }],
        });
        assert!(store.save_binding(&bad_alias).is_err());
    }

    #[test]
    fn save_binding_rejects_reserved_locus_prefix() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for alias in ["locus", "locusx", "locus-client"] {
            let b = Binding::from_body(BindingBody {
                id: format!("bnd_{alias}"),
                alias: (*alias).into(),
                tenant: "t".into(),
                principal: None,
                description: None,
                policy: Policy::default(),
                providers: vec![ProviderBinding {
                    provider: "github".into(),
                    account: "a".into(),
                    credential_ref: "phm:X".into(),
                    scope: Scope::default(),
                    upstream: None,
                }],
            });
            let err = store.save_binding(&b).unwrap_err();
            assert!(
                err.to_string().contains("reserved"),
                "alias {alias} must be rejected as reserved: {err}"
            );
            assert!(!store.bindings_dir().join(format!("{alias}.toml")).exists());
        }
        // Non-prefixed alias containing "locus" elsewhere is fine.
        let ok = Binding::from_body(BindingBody {
            id: "bnd_my-locus".into(),
            alias: "my-locus".into(),
            tenant: "t".into(),
            principal: None,
            description: None,
            policy: Policy::default(),
            providers: vec![ProviderBinding {
                provider: "github".into(),
                account: "a".into(),
                credential_ref: "phm:X".into(),
                scope: Scope::default(),
                upstream: None,
            }],
        });
        store.save_binding(&ok).unwrap();
    }

    #[test]
    fn engagement_init_and_close_archives_audit() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("locus-home");
        let project = dir.path().join("client");
        fs::create_dir_all(&project).unwrap();
        let store = Store::open(&home).unwrap();

        let init = store
            .engagement_init("acme", "acme-corp", &project, true, true, false)
            .unwrap();
        assert_eq!(init.alias, "acme");
        assert!(init.binding_path.exists());
        assert!(init.workspace_path.as_ref().unwrap().exists());
        assert!(init.readme_path.as_ref().unwrap().exists());
        assert!(init
            .credentials
            .iter()
            .all(|credential| !credential.present));
        assert!(init
            .credentials
            .iter()
            .all(|credential| credential.source == "phantom"));
        let init_json = serde_json::to_string(&init).unwrap();
        assert!(!init_json.contains("SUPABASE_ACME"));

        // Pin and generate audit, then close with archive
        store.pin("acme", &project, None, false).unwrap();
        assert!(store.require_active().is_ok());
        let closed = store.engagement_close("acme", true).unwrap();
        assert!(closed.left_session);
        assert!(closed.archive_path.is_some());
        let ap = PathBuf::from(closed.archive_path.as_ref().unwrap());
        assert!(ap.exists());
        let meta = engagement::read_meta(&store.engagements_dir(), "acme")
            .unwrap()
            .unwrap();
        assert_eq!(meta.status, "closed");
        // Binding file kept; vault secrets untouched
        assert!(store.load_binding("acme").is_ok());
        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::NotPinned
        ));
    }

    #[test]
    fn engagement_init_workspace_conflict_creates_nothing() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("locus-home");
        let project = dir.path().join("client");
        fs::create_dir_all(&project).unwrap();
        let existing = "version = 1\ndefault_binding = \"other\"\n";
        fs::write(project.join(".locus.toml"), existing).unwrap();
        let store = Store::open(&home).unwrap();

        let err = store
            .engagement_init("acme", "acme-corp", &project, true, true, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing was created"), "{err}");
        assert!(err.contains("--force"), "{err}");
        // Refused before any write: no binding, no engagement meta, workspace intact.
        assert!(matches!(
            store.load_binding("acme").unwrap_err(),
            LocusError::BindingNotFound(_)
        ));
        assert!(engagement::read_meta(&store.engagements_dir(), "acme")
            .unwrap()
            .is_none());
        assert_eq!(
            fs::read_to_string(project.join(".locus.toml")).unwrap(),
            existing
        );
        assert!(!project.join(".locus").exists());

        // The suggested retry (skip --workspace) now succeeds.
        let init = store
            .engagement_init("acme", "acme-corp", &project, false, false, false)
            .unwrap();
        assert!(init.binding_path.exists());
        assert!(init.workspace_path.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn engagement_init_never_writes_through_a_dangling_workspace_link() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let home = dir.path().join("locus-home");
        let project = dir.path().join("client");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink("../outside/planted.toml", project.join(".locus.toml")).unwrap();
        let store = Store::open(&home).unwrap();

        // A dangling link is an existing entry: refused without --force.
        let err = store
            .engagement_init("acme", "acme-corp", &project, true, false, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("nothing was created"), "{err}");
        assert!(!outside.join("planted.toml").exists());
        assert!(store.load_binding("acme").is_err());

        // --force replaces the link itself, never its target.
        let init = store
            .engagement_init("acme", "acme-corp", &project, true, false, true)
            .unwrap();
        assert!(!outside.join("planted.toml").exists());
        let wp = init.workspace_path.unwrap();
        assert!(!fs::symlink_metadata(&wp).unwrap().file_type().is_symlink());
        assert!(fs::read_to_string(&wp)
            .unwrap()
            .contains("default_binding = \"acme\""));
    }

    #[test]
    fn engagement_init_readme_or_workspace_obstruction_creates_nothing() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("locus-home");
        let store = Store::open(&home).unwrap();

        // `.locus` is a file: the README directory cannot be created.
        let p1 = dir.path().join("p1");
        fs::create_dir_all(&p1).unwrap();
        fs::write(p1.join(".locus"), "").unwrap();
        let err = store
            .engagement_init("acme", "acme-corp", &p1, false, true, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("nothing was created") && err.contains("--no-readme"),
            "{err}"
        );
        assert!(store.load_binding("acme").is_err());
        assert!(engagement::read_meta(&store.engagements_dir(), "acme")
            .unwrap()
            .is_none());

        // `.locus.toml` is a directory: even --force cannot replace it.
        let p2 = dir.path().join("p2");
        fs::create_dir_all(p2.join(".locus.toml")).unwrap();
        let err = store
            .engagement_init("acme", "acme-corp", &p2, true, false, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");
        assert!(store.load_binding("acme").is_err());
        assert!(engagement::read_meta(&store.engagements_dir(), "acme")
            .unwrap()
            .is_none());
        assert_eq!(fs::read_dir(&p2).unwrap().count(), 1, "no staged file left");

        // The retry the first error names succeeds.
        let init = store
            .engagement_init("acme", "acme-corp", &p1, false, false, false)
            .unwrap();
        assert!(init.binding_path.exists());
    }

    #[test]
    fn pin_auto_uses_workspace_default() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("home")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let project = dir.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(".locus.toml"),
            r#"
version = 1
default_binding = "acme"
"#,
        )
        .unwrap();
        let s = store.pin_auto(&project, None, false).unwrap();
        assert_eq!(s.binding_alias, "acme");
        assert!(matches!(s.source, PinSource::Dir { .. }));
    }

    #[test]
    fn auto_pin_refusal_is_an_honest_operator_delegation_error() {
        let err = Store::auto_pin_refusal().to_string();
        assert!(
            err.contains("auto-pin requires operator delegation"),
            "unexpected: {err}"
        );
        assert!(err.contains("locus enter"), "unexpected: {err}");
    }

    #[test]
    fn create_run_session_does_not_overwrite_active_pin() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();

        let active = store.pin("acme", dir.path(), None, false).unwrap();
        let active_id = active.session_id.clone();

        let (run_sess, run_path) = store
            .create_run_session("personal", dir.path(), None, false, false, "12345")
            .unwrap();
        assert_eq!(run_sess.binding_alias, "personal");
        assert!(run_path.exists());
        assert!(run_path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("run-"));

        // Global pin unchanged
        let still = store.active_session().unwrap().unwrap();
        assert_eq!(still.session_id, active_id);
        assert_eq!(still.binding_alias, "acme");

        // Run session has LOCUS-ready identity
        assert!(!run_sess.seal.is_empty());
        assert!(run_sess.binding_fp.is_some());
        assert!(matches!(run_sess.source, PinSource::Run));

        store.cleanup_run_session(&run_path, &run_sess).unwrap();
        assert!(!run_path.exists());
        // Active still fine
        assert_eq!(
            store.active_session().unwrap().unwrap().session_id,
            active_id
        );
    }

    #[test]
    fn create_run_session_works_without_global_pin() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        assert!(store.active_session().unwrap().is_none());

        let (run_sess, run_path) = store
            .create_run_session("acme", dir.path(), None, false, false, "pid99")
            .unwrap();
        assert_eq!(run_sess.binding_alias, "acme");
        assert!(store.active_session().unwrap().is_none());
        assert!(run_path.exists());
        store.cleanup_run_session(&run_path, &run_sess).unwrap();
    }

    #[test]
    fn create_run_session_share_pin_updates_active() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        let (run_sess, _) = store
            .create_run_session("personal", dir.path(), None, false, true, "share1")
            .unwrap();
        let active = store.active_session().unwrap().unwrap();
        assert_eq!(active.session_id, run_sess.session_id);
        assert_eq!(active.binding_alias, "personal");
    }

    #[test]
    fn create_ci_session_does_not_touch_active() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "create_ci_session_does_not_touch_active",
        ) {
            return;
        }
        std::env::remove_var("LOCUS_SESSION_ID");

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();

        let active = store.pin("acme", dir.path(), None, false).unwrap();
        let active_id = active.session_id.clone();

        let (ci, path) = store
            .create_ci_session("personal", dir.path(), false, Some(Duration::minutes(15)))
            .unwrap();
        assert_eq!(ci.binding_alias, "personal");
        assert!(matches!(ci.source, PinSource::Ci));
        assert!(path.exists());
        assert!(path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("ci-"));
        // TTL should be ~15m (binding max is 1h)
        let span = ci.expires_at - ci.pinned_at;
        assert!(span <= Duration::minutes(16));
        assert!(span >= Duration::minutes(14));

        // Global pin unchanged
        assert_eq!(
            store.active_session().unwrap().unwrap().session_id,
            active_id
        );

        // LOCUS_SESSION_ID resolves the CI session
        std::env::set_var("LOCUS_SESSION_ID", &ci.session_id);
        let resolved = store.require_active().unwrap();
        assert_eq!(resolved.session_id, ci.session_id);
        assert_eq!(resolved.binding_alias, "personal");
        std::env::remove_var("LOCUS_SESSION_ID");

        // After clearing env, active is still acme
        assert_eq!(
            store.active_session().unwrap().unwrap().binding_alias,
            "acme"
        );

        store.cleanup_ci_session(&path, &ci).unwrap();
        assert!(!path.exists());
    }

    /// Every file under LOCUS_HOME (recursively) must be free of `needle`.
    fn assert_no_file_contains(root: &Path, needle: &str) {
        fn walk(dir: &Path, needle: &str) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for ent in entries.flatten() {
                let path = ent.path();
                if path.is_dir() {
                    walk(&path, needle);
                } else if let Ok(raw) = fs::read_to_string(&path) {
                    assert!(
                        !raw.contains(needle),
                        "secret material leaked into {}",
                        path.display()
                    );
                }
            }
        }
        walk(root, needle);
    }

    #[test]
    fn mcp_grant_mint_verify_roundtrip_and_no_secret_at_rest() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();

        let (session, grant, token) = store
            .create_mcp_grant(
                "acme",
                dir.path(),
                Some(Duration::minutes(30)),
                Some("job-1".into()),
                false,
            )
            .unwrap();
        // Token shape: lmt_<16 hex>.<64 hex>, parseable, id matches grant.
        let (gid, secret) = parse_mcp_grant_token(&token).expect("token parses");
        assert_eq!(gid, grant.grant_id);
        assert!(is_safe_mcp_grant_id(gid));
        assert_eq!(secret.len(), 64);
        assert_eq!(grant.session_id, session.session_id);
        assert_eq!(grant.binding_alias, "acme");
        assert!(!grant.revoked);

        // active.json untouched; grant session resolvable + delegated.
        assert!(store.active_session().unwrap().is_none());
        let resolved = store
            .load_session_by_id_resolved(&grant.session_id)
            .unwrap()
            .expect("grant session resolvable");
        assert_eq!(resolved.session.authority, SessionAuthority::Delegated);

        // Verify roundtrip.
        let verified = store
            .verify_mcp_grant_token(&token)
            .expect("token verifies");
        assert_eq!(verified.grant_id, grant.grant_id);

        // Secret never at rest: not in the grant file, audit log, or ANY file.
        let grant_path = store
            .mcp_grants_dir()
            .join(format!("{}.json", grant.grant_id));
        assert!(grant_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&grant_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "grant file must be 0600");
        }
        assert_no_file_contains(dir.path(), secret);
        assert_no_file_contains(dir.path(), &token);
        let audit_raw = fs::read_to_string(store.audit_path()).unwrap();
        assert!(audit_raw.contains("mcp.grant_mint"));
        assert!(!audit_raw.contains("lmt_"), "token leaked into audit");

        // list surfaces it.
        let listed = store.list_mcp_grants().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].grant_id, grant.grant_id);
    }

    #[test]
    fn mcp_grant_verify_fail_closed_matrix() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let (_s, grant, token) = store
            .create_mcp_grant("acme", dir.path(), Some(Duration::minutes(30)), None, false)
            .unwrap();

        let is_invalid = |t: &str| {
            matches!(
                store.verify_mcp_grant_token(t),
                Err(McpGrantAuthError::Invalid { .. })
            )
        };
        // Malformed / unknown / wrong secret → uniform Invalid.
        assert!(is_invalid(""));
        assert!(is_invalid("not-a-token"));
        assert!(is_invalid(&format!(
            "lmt_{}.{}",
            "0".repeat(16),
            "0".repeat(64)
        )));
        let (gid, _) = parse_mcp_grant_token(&token).unwrap();
        assert!(is_invalid(&format!("lmt_{gid}.{}", "0".repeat(64))));

        // Tampered token_seal → Invalid (MAC mismatch).
        let path = store.mcp_grants_dir().join(format!("{gid}.json"));
        let mut g: McpGrant = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let original = fs::read_to_string(&path).unwrap();
        g.token_seal = "hmac-sha256:deadbeef".into();
        fs::write(&path, serde_json::to_string_pretty(&g).unwrap()).unwrap();
        assert!(is_invalid(&token));
        fs::write(&path, &original).unwrap();

        // Corrupt file → Invalid.
        fs::write(&path, "{not json").unwrap();
        assert!(is_invalid(&token));
        fs::write(&path, &original).unwrap();

        // Expired (MAC still valid) → Expired, not Invalid.
        let mut g: McpGrant = serde_json::from_str(&original).unwrap();
        g.expires_at = Utc::now() - Duration::minutes(1);
        fs::write(&path, serde_json::to_string_pretty(&g).unwrap()).unwrap();
        assert!(matches!(
            store.verify_mcp_grant_token(&token),
            Err(McpGrantAuthError::Expired { .. })
        ));
        fs::write(&path, &original).unwrap();

        // Revoked flag → Invalid (uniform; revocation is not advertised).
        let mut g: McpGrant = serde_json::from_str(&original).unwrap();
        g.revoked = true;
        fs::write(&path, serde_json::to_string_pretty(&g).unwrap()).unwrap();
        assert!(is_invalid(&token));
        fs::write(&path, &original).unwrap();

        // Deleted grant file → Invalid.
        fs::remove_file(&path).unwrap();
        assert!(is_invalid(&token));
        let _ = grant;
    }

    #[test]
    fn mcp_grant_dead_flag_only_for_revoked_or_deleted() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let (_s, grant, token) = store
            .create_mcp_grant("acme", dir.path(), Some(Duration::minutes(30)), None, false)
            .unwrap();
        let (gid, _) = parse_mcp_grant_token(&token).unwrap();
        let dead_of = |t: &str| match store.verify_mcp_grant_token(t) {
            Err(McpGrantAuthError::Invalid { grant_dead, .. }) => grant_dead,
            other => panic!("expected Invalid, got {other:?}"),
        };

        // Parse failure: no grant id, never dead.
        assert!(!dead_of("not-a-token"));
        // MAC mismatch on a LIVE grant: NOT dead — a forged token naming a
        // real grant must never be able to trigger a session/worker sweep.
        assert!(!dead_of(&format!("lmt_{gid}.{}", "0".repeat(64))));

        // Revoked-marked record (crash between mark + delete): dead.
        let path = store.mcp_grants_dir().join(format!("{gid}.json"));
        let original = fs::read_to_string(&path).unwrap();
        let mut g: McpGrant = serde_json::from_str(&original).unwrap();
        g.revoked = true;
        fs::write(&path, serde_json::to_string_pretty(&g).unwrap()).unwrap();
        assert!(dead_of(&token), "MAC-verified revoked grant is dead");
        fs::write(&path, &original).unwrap();

        // Full revoke (deletes the record): dead — the running MT server uses
        // this to sweep the grant's sessions and tear down its workers.
        store.revoke_mcp_grant(&grant.grant_id).unwrap().unwrap();
        assert!(dead_of(&token), "deleted grant record is dead");
    }

    #[test]
    fn mcp_grant_revoke_removes_grant_session_and_worker_home() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let (session, grant, token) = store
            .create_mcp_grant("acme", dir.path(), Some(Duration::minutes(30)), None, false)
            .unwrap();
        let worker_home = PathBuf::from(&session.worker_home);
        fs::create_dir_all(&worker_home).unwrap();
        let session_path = store
            .load_session_by_id_resolved(&grant.session_id)
            .unwrap()
            .unwrap()
            .path;

        let revoked = store.revoke_mcp_grant(&grant.grant_id).unwrap().unwrap();
        assert!(revoked.revoked);
        assert!(!store
            .mcp_grants_dir()
            .join(format!("{}.json", grant.grant_id))
            .exists());
        assert!(!session_path.exists(), "grant session file must be removed");
        assert!(!worker_home.exists(), "worker home must be removed");
        assert!(matches!(
            store.verify_mcp_grant_token(&token),
            Err(McpGrantAuthError::Invalid { .. })
        ));
        // Idempotent: second revoke is a no-op.
        assert!(store.revoke_mcp_grant(&grant.grant_id).unwrap().is_none());
        let audit_raw = fs::read_to_string(store.audit_path()).unwrap();
        assert!(audit_raw.contains("mcp.grant_revoke"));
    }

    #[test]
    fn check_drift_and_freeze_for_freezes_only_that_grant() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("beta", "beta-corp", "p2"))
            .unwrap();
        store
            .save_binding(&sample_binding("gamma", "gamma-corp", "p3"))
            .unwrap();

        // Global pin + two grants.
        let active = store.pin("gamma", dir.path(), None, false).unwrap();
        let (_sa, grant_a, _ta) = store
            .create_mcp_grant("acme", dir.path(), Some(Duration::minutes(30)), None, false)
            .unwrap();
        let (_sb, grant_b, _tb) = store
            .create_mcp_grant("beta", dir.path(), Some(Duration::minutes(30)), None, false)
            .unwrap();

        // Mutate acme's binding material → drift for grant A only.
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1-changed"))
            .unwrap();

        let resolved_a = store
            .load_session_by_id_resolved(&grant_a.session_id)
            .unwrap()
            .unwrap();
        let drift_a = store.check_drift_and_freeze_for(&resolved_a).unwrap();
        assert!(!drift_a.ok);
        assert!(drift_a.frozen, "grant A must freeze on providers drift");

        // Grant A's session FILE is frozen; B and active are untouched.
        let re_a = store
            .load_session_by_id_resolved(&grant_a.session_id)
            .unwrap()
            .unwrap();
        assert!(re_a.session.frozen);
        let re_b = store
            .load_session_by_id_resolved(&grant_b.session_id)
            .unwrap()
            .unwrap();
        assert!(!re_b.session.frozen, "grant B must not be frozen");
        let drift_b = store.check_drift_and_freeze_for(&re_b).unwrap();
        assert!(drift_b.ok, "grant B stays healthy: {:?}", drift_b.issues);
        let active_now = store.active_session().unwrap().unwrap();
        assert_eq!(active_now.session_id, active.session_id);
        assert!(!active_now.frozen, "active.json must be untouched");
    }

    #[test]
    fn whoami_for_reports_grant_binding() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("beta", "beta-corp", "p2"))
            .unwrap();
        store.pin("beta", dir.path(), None, false).unwrap();

        let (_s, grant, _t) = store
            .create_mcp_grant("acme", dir.path(), Some(Duration::minutes(30)), None, false)
            .unwrap();
        let resolved = store
            .load_session_by_id_resolved(&grant.session_id)
            .unwrap()
            .unwrap();
        let who = store.whoami_for(&resolved).unwrap();
        assert_eq!(who.binding_alias, "acme");
        assert_eq!(who.tenant, "acme-corp");
        assert_eq!(who.session_id, grant.session_id);
        // Global whoami still answers as the operator pin.
        assert_eq!(store.whoami().unwrap().binding_alias, "beta");
    }

    #[test]
    fn create_ci_session_ttl_capped_by_max_ttl() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // sample_binding has max_ttl = 1h
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let (ci, path) = store
            .create_ci_session("acme", dir.path(), false, Some(Duration::hours(48)))
            .unwrap();
        let span = ci.expires_at - ci.pinned_at;
        assert!(span <= Duration::hours(1) + Duration::seconds(5));
        store.cleanup_ci_session(&path, &ci).unwrap();
    }

    #[test]
    fn pin_with_ttl_shortens_expiry() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let s = store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(2)))
            .unwrap();
        let span = s.expires_at - s.pinned_at;
        assert!(span <= Duration::minutes(2) + Duration::seconds(5));
        assert!(span >= Duration::minutes(1) + Duration::seconds(55));
    }

    #[test]
    fn pin_with_ttl_capped_by_max_ttl() {
        // sample_binding has max_ttl = 1h; a 48h request must be clamped.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let s = store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::hours(48)))
            .unwrap();
        let span = s.expires_at - s.pinned_at;
        assert!(span <= Duration::hours(1) + Duration::seconds(5));
    }

    #[test]
    fn default_ttl_used_when_no_flag_and_flag_beats_default() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.default_ttl = Some("30m".into());
        store.save_binding(&b).unwrap();

        // No explicit request → policy.default_ttl wins over max_ttl.
        let s = store.pin("acme", dir.path(), None, false).unwrap();
        let span = s.expires_at - s.pinned_at;
        assert!(span <= Duration::minutes(30) + Duration::seconds(5));
        assert!(span >= Duration::minutes(29));

        // Explicit request beats default_ttl.
        let s = store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(5)))
            .unwrap();
        let span = s.expires_at - s.pinned_at;
        assert!(span <= Duration::minutes(5) + Duration::seconds(5));

        // Audit trail records ttl_secs + ttl_source (values-free).
        let events = store.read_audit_events().unwrap();
        let sources: Vec<String> = events
            .iter()
            .filter(|e| e.op == "session.pin")
            .filter_map(|e| e.detail.as_ref())
            .filter_map(|d| d.get("ttl_source"))
            .map(|v| v.as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(sources, vec!["binding_default", "flag"]);
    }

    #[test]
    fn default_ttl_capped_by_max_ttl() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.default_ttl = Some("4h".into()); // max_ttl = 1h
        store.save_binding(&b).unwrap();
        let s = store.pin("acme", dir.path(), None, false).unwrap();
        let span = s.expires_at - s.pinned_at;
        assert!(span <= Duration::hours(1) + Duration::seconds(5));
    }

    #[test]
    fn expired_ttl_session_fails_verify_without_timer() {
        // Auto-leave needs no timer: expiry is enforced passively by verify()
        // on the next privileged op.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        expire_active_in_place(&store);
        let s: Session =
            serde_json::from_slice(&fs::read(store.active_session_path()).unwrap()).unwrap();
        let key = store.seal_key().unwrap();
        let err = s.verify(&key).unwrap_err();
        assert!(matches!(err, LocusError::SessionExpired(_)));
        // Fail closed on the store surface too.
        assert!(store.require_active().is_err());
        // The error names the recovery, and that recovery works.
        let msg = err.to_string();
        assert!(msg.contains("locus leave --force"), "{msg}");
        assert!(msg.contains("locus enter"), "{msg}");
        assert!(matches!(
            store.pin("acme", dir.path(), None, false),
            Err(LocusError::SessionExpired(_))
        ));
    }

    fn renewable_binding(lifetime: Option<&str>) -> Binding {
        let mut b = sample_binding("acme", "acme-corp", "p1");
        b.policy.max_session_lifetime = lifetime.map(Into::into);
        b
    }

    /// Rewrite active.json as an authentic but already-expired pin.
    fn expire_active_in_place(store: &Store) {
        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.pinned_at = Utc::now() - Duration::hours(2);
        s.expires_at = Utc::now() - Duration::minutes(5);
        s.reseal(&store.seal_key().unwrap());
        fs::write(&path, serde_json::to_vec(&s).unwrap()).unwrap();
    }

    #[test]
    fn leave_on_expired_session_clears_it() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(None)).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        expire_active_in_place(&store);
        assert!(matches!(
            store.require_active(),
            Err(LocusError::SessionExpired(_))
        ));
        // The CLI boundary gate treats the expired pin as absent.
        store.require_local_control("locus leave").unwrap();
        let left = store.leave().unwrap().expect("expired pin is returned");
        assert!(left.is_expired());
        assert!(!store.active_session_path().exists());
        assert!(store.leave().unwrap().is_none());
    }

    #[test]
    fn enter_over_expired_session_requires_explicit_teardown() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(None)).unwrap();
        let old = store.pin("acme", dir.path(), None, false).unwrap();
        expire_active_in_place(&store);
        let before = fs::read(store.active_session_path()).unwrap();
        assert!(matches!(
            store.pin("acme", dir.path(), None, false),
            Err(LocusError::SessionExpired(_))
        ));
        assert_eq!(fs::read(store.active_session_path()).unwrap(), before);
        let audit = fs::read_to_string(store.audit_path()).unwrap();
        assert!(!audit.contains("session.replace_stale"));
        store.force_leave("operator forced leave", false).unwrap();
        let new = store.pin("acme", dir.path(), None, false).unwrap();
        assert_ne!(old.session_id, new.session_id);
        assert!(store.require_active().is_ok());
    }

    #[test]
    fn renew_within_cap_extends_expiry_and_keeps_identity() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(Some("3h"))).unwrap();
        let s = store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(10)))
            .unwrap();
        let out = store.renew_active().unwrap();
        assert_eq!(out.session.session_id, s.session_id);
        assert_eq!(out.session.binding_id, s.binding_id);
        assert_eq!(out.session.binding_alias, s.binding_alias);
        assert_eq!(out.session.pinned_at, s.pinned_at);
        assert_eq!(out.capped_by, "max_ttl");
        assert!(out.session.expires_at > s.expires_at + Duration::minutes(40));
        // max_ttl (1h) still caps each renew.
        assert!(out.session.expires_at <= Utc::now() + Duration::hours(1));
        assert_eq!(out.previous_expires_at, s.expires_at);
        // The renewed pin is fully live under the broker.
        assert_eq!(
            store.require_active().unwrap().expires_at,
            out.session.expires_at
        );
    }

    #[test]
    fn renew_past_cap_or_lifetime_is_refused() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        // Already at max_ttl: nothing to extend.
        store.save_binding(&renewable_binding(Some("3h"))).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let err = store.renew_active().unwrap_err().to_string();
        assert!(err.contains("would not extend"), "{err}");
        // Lifetime bound below the current expiry: refused.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(Some("2m"))).unwrap();
        store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(5)))
            .unwrap();
        let err = store.renew_active().unwrap_err().to_string();
        assert!(err.contains("human re-pin required"), "{err}");
        // Renew is opt-in: no policy.max_session_lifetime, no renew.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(None)).unwrap();
        store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(5)))
            .unwrap();
        let err = store.renew_active().unwrap_err().to_string();
        assert!(err.contains("renew is disabled"), "{err}");
    }

    #[test]
    fn renew_on_expired_session_is_refused() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(Some("1d"))).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        expire_active_in_place(&store);
        let err = store.renew_active().unwrap_err().to_string();
        assert!(err.contains("expired"), "{err}");
        assert!(err.contains("human re-pin required"), "{err}");
    }

    #[test]
    fn renew_refused_after_binding_identity_change() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(Some("1d"))).unwrap();
        store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(5)))
            .unwrap();
        let mut b = renewable_binding(Some("1d"));
        b.tenant = "other-tenant".into();
        store.save_binding(&b).unwrap();
        assert!(matches!(
            store.renew_active(),
            Err(LocusError::BindingAuthorityMismatch(_))
        ));
    }

    #[test]
    fn stale_generation_refused_for_renew_and_explicit_enter() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(Some("1d"))).unwrap();
        store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(5)))
            .unwrap();
        let path = store.active_session_path();
        let replay = fs::read(&path).unwrap();
        // Renew supersedes the old generation at the broker...
        store.renew_active().unwrap();
        // ...so a restored pre-renew record is stale: renew and use refuse.
        fs::write(&path, &replay).unwrap();
        let err = store.renew_active().unwrap_err();
        assert!(matches!(err, LocusError::AuthorityAnchorMismatch), "{err}");
        assert!(err.to_string().contains("human re-pin required"));
        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::AuthorityAnchorMismatch
        ));
        // The live-pin control gate still refuses the stale generation with
        // `human re-pin required`: a stale live pin never takes the expired
        // shortcut.
        assert!(matches!(
            store.require_local_control("locus leave"),
            Err(LocusError::AuthorityAnchorMismatch)
        ));
    }

    #[test]
    fn renew_commit_refuses_when_pin_left_mid_renew() {
        // Post-merge review of #193: a `locus leave` that lands between
        // renew's read and its write must not be undone by renew.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(Some("1d"))).unwrap();
        store
            .pin_with_ttl("acme", dir.path(), None, false, Some(Duration::minutes(5)))
            .unwrap();
        let path = store.active_session_path();
        let original: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // The concurrent leave completes first.
        store.leave().unwrap().expect("live pin is left");
        assert!(!path.exists());
        // Renew's broker round trip then re-issues the old session.
        let mut renewed = original.clone();
        renewed.expires_at += Duration::minutes(30);
        renewed.authority_anchor = Some(store.issue_session_authority(&renewed).unwrap());
        renewed.reseal(&store.seal_key().unwrap());
        let err = store
            .commit_renew(&path, &original.seal, &renewed)
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed during renew"), "{err}");
        // The leave stands: no pin on disk, and the generation renew issued
        // was revoked at the broker.
        assert!(!path.exists());
        assert!(store.validate_session_authority(&renewed).is_err());
        let audit = fs::read_to_string(store.audit_path()).unwrap();
        assert!(audit.contains("session.renew_aborted"), "{audit}");
    }

    #[test]
    fn enter_over_live_pin_still_runs_full_authority_gate() {
        // A live, current pin is replaced only through the full gate (seal +
        // capability + broker validation); it never takes the expired
        // shortcut, and a tampered live pin is refused.
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.save_binding(&renewable_binding(None)).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        assert!(store
            .require_local_control_to_replace_active("locus enter")
            .unwrap()
            .is_none());
        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.expires_at = Utc::now() - Duration::minutes(1); // expired but NOT resealed
        fs::write(&path, serde_json::to_vec(&s).unwrap()).unwrap();
        assert!(matches!(
            store.require_local_control_to_replace_active("locus enter"),
            Err(LocusError::InvalidSeal)
        ));
    }

    #[test]
    fn create_ci_session_respects_workspace_allowlist() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();
        let project = dir.path().join("proj");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(".locus.toml"),
            r#"
version = 1
default_binding = "acme"
allowed_bindings = ["acme"]
"#,
        )
        .unwrap();

        let err = store
            .create_ci_session("personal", &project, false, Some(Duration::minutes(5)))
            .unwrap_err();
        assert!(matches!(err, LocusError::BindingNotAllowed { .. }));
        // The refusal names the policy file, what it allows, and the overrides.
        let msg = err.to_string();
        assert!(
            msg.contains(&project.join(".locus.toml").display().to_string()),
            "{msg}"
        );
        assert!(msg.contains("allows: acme"), "{msg}");
        assert!(msg.contains("add `personal` to allowed_bindings"), "{msg}");
        assert!(msg.contains("--force"), "{msg}");

        // --force bypasses
        let (ci, path) = store
            .create_ci_session("personal", &project, true, Some(Duration::minutes(5)))
            .unwrap();
        assert_eq!(ci.binding_alias, "personal");
        store.cleanup_ci_session(&path, &ci).unwrap();
    }

    #[test]
    fn create_ci_session_audits_mint() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let (ci, path) = store
            .create_ci_session("acme", dir.path(), false, Some(Duration::minutes(10)))
            .unwrap();
        let events = store.read_audit_events().unwrap();
        assert!(events.iter().any(|e| e.op == "ci.mint"));
        store.cleanup_ci_session(&path, &ci).unwrap();
    }

    #[test]
    fn exact_ci_drift_freezes_ci_file_without_replacing_global_pin() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "exact_ci_drift_freezes_ci_file_without_replacing_global_pin",
        ) {
            return;
        }
        std::env::remove_var("LOCUS_SESSION_ID");

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut acme = sample_binding("acme", "acme-corp", "p1");
        store.save_binding(&acme).unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();
        let global = store.pin("personal", dir.path(), None, false).unwrap();
        let (ci, ci_path) = store
            .create_ci_session("acme", dir.path(), false, Some(Duration::minutes(10)))
            .unwrap();

        acme.providers[0].scope.project_ref = Some("drifted".into());
        store.save_binding(&acme).unwrap();
        std::env::set_var("LOCUS_SESSION_ID", &ci.session_id);
        let drift = store.check_drift_and_freeze().unwrap();
        assert!(drift.frozen);
        std::env::remove_var("LOCUS_SESSION_ID");

        let still_global = store.active_session().unwrap().unwrap();
        assert_eq!(still_global.session_id, global.session_id);
        assert_eq!(still_global.binding_alias, "personal");
        assert!(!still_global.frozen);

        let frozen_ci: Session =
            serde_json::from_str(&fs::read_to_string(&ci_path).unwrap()).unwrap();
        assert_eq!(frozen_ci.session_id, ci.session_id);
        assert!(frozen_ci.frozen);
        frozen_ci.verify_seal(&store.seal_key().unwrap()).unwrap();
        store.cleanup_ci_session(&ci_path, &frozen_ci).unwrap();
    }

    #[test]
    fn locus_session_id_missing_does_not_fallthrough() {
        if !crate::test_support::run_in_isolated_process(
            module_path!(),
            "locus_session_id_missing_does_not_fallthrough",
        ) {
            return;
        }
        std::env::remove_var("LOCUS_SESSION_ID");

        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        std::env::set_var("LOCUS_SESSION_ID", "ses_doesnotexist0000");
        // Fail closed: env points at missing session → NotPinned, not active.json
        assert!(store.require_active().is_err());
        std::env::remove_var("LOCUS_SESSION_ID");
        assert!(store.require_active().is_ok());
    }

    #[test]
    fn check_drift_and_freeze_on_providers_change() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        store.save_binding(&b).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        assert!(store.verify_runtime().unwrap().ok);

        // Mutate provider scope under the pin
        b.providers[0].scope.project_ref = Some("mutated_ref".into());
        store.save_binding(&b).unwrap();

        let d = store.check_drift_and_freeze().unwrap();
        assert!(!d.ok);
        assert!(d.frozen);
        assert!(d.issues.iter().any(|i| i == "providers_drift"));
        assert!(d.issues.iter().any(|i| i == "session_frozen"));

        let sess = store.active_session().unwrap().unwrap();
        assert!(sess.frozen);
        assert!(matches!(
            store.require_active().unwrap_err(),
            LocusError::SessionFrozen(_)
        ));

        // The exec fast path passes the binding it just loaded. Drift still
        // freezes, and the broker is asked again before that write.
        b.providers[0].scope.project_ref = Some("p1".into());
        store.save_binding(&b).unwrap();
        store.leave().unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let resolved = store.require_active_resolved().unwrap();
        b.providers[0].scope.project_ref = Some("mutated_again".into());
        store.save_binding(&b).unwrap();
        let fresh = store.check_drift_and_freeze_fresh(&resolved, &b).unwrap();
        assert!(!fresh.ok);
        assert!(fresh.frozen);
        assert!(fresh.seal_ok);
        assert!(fresh.issues.iter().any(|i| i == "providers_drift"));
        assert!(store.active_session().unwrap().unwrap().frozen);

        // Re-pin clears freeze
        store.leave().unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        assert!(store.verify_runtime().unwrap().ok);
        assert!(!store.active_session().unwrap().unwrap().frozen);
    }

    #[test]
    fn check_drift_and_freeze_on_tenant_change() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        store.save_binding(&b).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();

        b.tenant = "evil-corp".into();
        store.save_binding(&b).unwrap();
        let d = store.check_drift_and_freeze().unwrap();
        assert!(d.frozen);
        assert!(d.issues.iter().any(|i| i == "tenant_drift"));
    }

    #[test]
    fn fresh_drift_does_not_trust_same_id_with_a_different_alias() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pinned = sample_binding("acme", "acme-corp", "p1");
        store.save_binding(&pinned).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let resolved = store.require_active_resolved().unwrap();

        // Same id as the pin, different alias, and material that would freeze
        // the session if this value were trusted in place of the loaded file.
        let mut other = sample_binding("other", "elsewhere", "should_not_count");
        other.id = pinned.id.clone();
        let drift = store
            .check_drift_and_freeze_fresh(&resolved, &other)
            .unwrap();
        assert!(
            drift.ok,
            "same id with a different alias must not replace the pinned binding: {:?}",
            drift.issues
        );
        assert!(!drift.frozen);
        assert!(!store.active_session().unwrap().unwrap().frozen);
    }

    #[test]
    #[cfg(unix)]
    fn fresh_freeze_does_not_write_when_broker_recheck_fails() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut b = sample_binding("acme", "acme-corp", "p1");
        store.save_binding(&b).unwrap();
        store.pin("acme", dir.path(), None, false).unwrap();
        let resolved = store.require_active_resolved().unwrap();

        b.providers[0].scope.project_ref = Some("mutated_ref".into());
        store.save_binding(&b).unwrap();
        crate::authority_anchor::retire_for_test(dir.path()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40));

        let drift = store.check_drift_and_freeze_fresh(&resolved, &b).unwrap();
        assert!(!drift.ok);
        assert!(
            !drift.frozen,
            "a failed broker re-check must not freeze the session"
        );
        assert!(drift.issues.iter().any(|i| i == "providers_drift"));
        assert!(drift.issues.iter().any(|i| {
            matches!(
                i.as_str(),
                "authority_anchor_unavailable"
                    | "authority_anchor_mismatch"
                    | "executor_authority_unavailable"
            )
        }));
        assert!(!store.active_session().unwrap().unwrap().frozen);
    }

    #[test]
    fn pin_namespaced_two_bindings() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();

        let s = store
            .pin_namespaced_with_ttl(
                &["acme".into(), "personal".into()],
                dir.path(),
                Some("cli".into()),
                false,
                None,
            )
            .unwrap();
        assert!(s.is_namespaced());
        assert_eq!(s.binding_alias, "acme");
        assert_eq!(s.namespaces, vec!["personal".to_string()]);
        assert_eq!(s.all_aliases(), vec!["acme", "personal"]);
        assert_eq!(s.namespace_fps.len(), 1);
        assert!(s.binding_fp.is_some());

        let d = store.verify_runtime().unwrap();
        assert!(d.ok);

        // Drift on secondary freezes
        let mut personal = store.load_binding("personal").unwrap();
        personal.providers[0].account = "mutated".into();
        store.save_binding(&personal).unwrap();
        let d2 = store.check_drift_and_freeze().unwrap();
        assert!(d2.frozen);
        assert!(d2
            .issues
            .iter()
            .any(|i| i == "namespace_drift" || i == "providers_drift"));
    }

    /// `check_drift_and_freeze_checked` hands back exactly what a healthy
    /// drift check followed by `require_active` + per-alias `load_binding`
    /// returned (MCP's old two-pass path), and nothing for an unhealthy pin.
    #[test]
    fn checked_drift_returns_require_active_bindings_only_when_healthy() {
        let _env_guard = lock_session_env();
        std::env::remove_var("LOCUS_SESSION_ID");
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();
        let checked = |store: &Store| {
            let resolved = store.resolve_active_session().unwrap().unwrap();
            store.check_drift_and_freeze_checked(&resolved).unwrap()
        };
        let two_pass = |store: &Store| {
            let session = store.require_active().unwrap();
            let bindings: Vec<(String, Binding)> = session
                .all_aliases()
                .into_iter()
                .map(|alias| {
                    let b = store.load_binding(&alias).unwrap();
                    (alias, b)
                })
                .collect();
            (session, bindings)
        };

        // Exclusive pin.
        store.pin("acme", dir.path(), None, false).unwrap();
        let (drift, got) = checked(&store);
        assert!(drift.ok);
        assert_eq!(got.unwrap(), two_pass(&store));

        // Namespaced pin, primary first then namespaces.
        store
            .pin_namespaced_with_ttl(
                &["acme".into(), "personal".into()],
                dir.path(),
                None,
                false,
                None,
            )
            .unwrap();
        let (drift, got) = checked(&store);
        assert!(drift.ok);
        let got = got.unwrap();
        assert_eq!(
            got.1.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(),
            ["acme", "personal"]
        );
        assert_eq!(got, two_pass(&store));

        // Secondary drift: the check freezes and returns no session.
        let mut personal = store.load_binding("personal").unwrap();
        personal.providers[0].account = "mutated".into();
        store.save_binding(&personal).unwrap();
        let (drift, got) = checked(&store);
        assert!(drift.frozen && !drift.ok);
        assert!(got.is_none());
        // Already frozen: still nothing.
        assert!(checked(&store).1.is_none());

        // Tampered seal: nothing, and nothing rewritten.
        store.pin("acme", dir.path(), None, false).unwrap();
        let path = store.active_session_path();
        let mut s: Session = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        s.seal = "deadbeef".into();
        let tampered = serde_json::to_string(&s).unwrap();
        fs::write(&path, &tampered).unwrap();
        let (drift, got) = checked(&store);
        assert!(!drift.ok && !drift.seal_ok);
        assert!(got.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), tampered);
    }

    #[test]
    fn pin_namespaced_requires_two() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        assert!(store
            .pin_namespaced_with_ttl(&["acme".into()], dir.path(), None, false, None)
            .is_err());
    }

    #[test]
    fn graph_export_import_roundtrip() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path().join("src")).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "proj_acme"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "proj_me"))
            .unwrap();
        store
            .save_workspace_template(
                "acme",
                &WorkspaceConfig {
                    version: 1,
                    default_binding: Some("acme".into()),
                    allowed_bindings: vec!["acme".into()],
                    require_pin: true,
                    child_rss_cap_bytes: None,
                },
            )
            .unwrap();

        let out = dir.path().join("team.locusgraph");
        let exp = store.graph_export(None, &out, "test").expect("export");
        assert_eq!(exp.binding_aliases.len(), 2);
        assert!(exp.workspace_names.contains(&"acme".to_string()));
        assert!(out.exists());

        // Ciphertext must not contain plaintext credential refs or alias secrets
        let raw = fs::read(&out).unwrap();
        assert!(raw.starts_with(crate::graph::MAGIC));
        let as_str = String::from_utf8_lossy(&raw);
        assert!(
            !as_str.contains("phm:SUPABASE_ACME"),
            "encrypted file must not leak cleartext credential_refs"
        );
        assert!(!as_str.contains("proj_acme"));

        // Import into a fresh home
        let dest = Store::open(dir.path().join("dst")).unwrap();
        let imp = dest.graph_import(&out, "test", false).expect("import");
        assert_eq!(imp.bindings_imported.len(), 2);
        assert!(imp.bindings_skipped.is_empty());
        assert_eq!(imp.workspaces_imported, vec!["acme".to_string()]);

        let acme = dest.load_binding("acme").unwrap();
        assert_eq!(acme.tenant, "acme-corp");
        assert_eq!(
            acme.provider("supabase").unwrap().credential_ref,
            "phm:SUPABASE_ACME"
        );
        assert_eq!(
            acme.provider("supabase")
                .unwrap()
                .scope
                .project_ref
                .as_deref(),
            Some("proj_acme")
        );
        let ws = dest
            .list_workspace_templates()
            .unwrap()
            .into_iter()
            .find(|t| t.name == "acme")
            .unwrap()
            .config;
        assert_eq!(ws.default_binding.as_deref(), Some("acme"));
        assert!(ws.require_pin);

        // Re-import without force skips existing
        let imp2 = dest.graph_import(&out, "test", false).unwrap();
        assert!(imp2.bindings_imported.is_empty());
        assert_eq!(imp2.bindings_skipped.len(), 2);

        // force overwrites
        let imp3 = dest.graph_import(&out, "test", true).unwrap();
        assert_eq!(imp3.bindings_imported.len(), 2);

        // Audit events recorded
        let events = store.read_audit_events().unwrap();
        assert!(events.iter().any(|e| e.op == "graph.export"));
        let events_d = dest.read_audit_events().unwrap();
        assert!(events_d.iter().any(|e| e.op == "graph.import"));
    }

    #[test]
    fn graph_export_filter_bindings() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_binding(&sample_binding("personal", "personal", "p2"))
            .unwrap();
        let out = dir.path().join("partial.locusgraph");
        let exp = store
            .graph_export(Some(&["acme".into()]), &out, "test")
            .unwrap();
        assert_eq!(exp.binding_aliases, vec!["acme".to_string()]);

        let dest = Store::open(dir.path().join("dst")).unwrap();
        let imp = dest.graph_import(&out, "test", false).unwrap();
        assert_eq!(imp.bindings_imported, vec!["acme".to_string()]);
        assert!(dest.load_binding("personal").is_err());
    }

    #[test]
    fn graph_list_surface() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        store
            .save_workspace_template(
                "acme",
                &WorkspaceConfig {
                    version: 1,
                    default_binding: Some("acme".into()),
                    allowed_bindings: vec!["acme".into()],
                    require_pin: true,
                    child_rss_cap_bytes: None,
                },
            )
            .unwrap();
        let list = store.graph_list().unwrap();
        assert!(list.iter().any(|e| e.kind == "binding" && e.name == "acme"));
        assert!(list
            .iter()
            .any(|e| e.kind == "workspace" && e.name == "acme"));
        // List output carries sources only, never locator names.
        let acme = list
            .iter()
            .find(|e| e.name == "acme" && e.kind == "binding");
        let credentials = &acme.unwrap().credentials;
        assert!(credentials.iter().all(|credential| !credential.present));
        assert!(credentials
            .iter()
            .all(|credential| credential.source == "phantom"));
        assert!(!serde_json::to_string(&list)
            .unwrap()
            .contains("SUPABASE_ACME"));
    }

    #[test]
    fn graph_wrong_passphrase_fails() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .save_binding(&sample_binding("acme", "acme-corp", "p1"))
            .unwrap();
        let out = dir.path().join("g.locusgraph");
        store.graph_export(None, &out, "correct").unwrap();
        let dest = Store::open(dir.path().join("dst")).unwrap();
        let err = dest.graph_import(&out, "wrong", false).unwrap_err();
        assert!(
            err.to_string().contains("decrypt") || err.to_string().contains("passphrase"),
            "{err}"
        );
    }

    #[test]
    fn capability_ticket_mint_and_verify() {
        let dir = tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let t = store
            .mint_capability_ticket("ses_1", "bnd_acme", "github.scope")
            .unwrap();
        assert!(t.ticket_id.starts_with("cap_"));
        let key = store.seal_key().unwrap();
        ticket::verify_ticket(&key, &t).unwrap();

        // Wrong tool fails
        let mut wrong_tool = t.clone();
        wrong_tool.tool = "other.tool".into();
        let err = ticket::verify_ticket(&key, &wrong_tool).unwrap_err();
        assert!(err.to_string().contains("HMAC") || err.to_string().contains("mismatch"));

        // Cross-store with different daemon key fails
        let other = Store::open(dir.path().join("other-home")).unwrap();
        assert!(ticket::verify_ticket(&other.seal_key().unwrap(), &t).is_err());
    }
}
