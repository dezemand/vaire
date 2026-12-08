//! Writing `.vaire/packages/<name>` entries — the one place a link is created.
//!
//! Two callers share this: `vaire add --link <path>` (explicit — a bad path is a usage
//! error) and local-packages discovery (automatic — a failure is a reported note). The
//! validation is identical; only the error *phrasing* differs, so planning returns a
//! structured [`LinkError`] and the caller renders it.
//!
//! Planning is separated from committing so a rejection leaves **nothing** written: `vaire
//! add --link` validates before it touches the manifest (cli.md §4.2a).

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::corpus::repo::Repo;
use crate::error::Result;

/// Why a link could not be planned. The cases differ only in how a caller phrases them:
/// `Target` is about the package being linked to, `Entry` about the slot it goes in.
#[derive(Debug)]
pub enum LinkError {
    Target(String),
    Entry(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkError::Target(m) | LinkError::Entry(m) => f.write_str(m),
        }
    }
}

/// A fully-validated link, ready to commit: everything that can be *rejected* has been.
pub struct LinkPlan {
    entry: PathBuf,
    /// The symlink target as it will be stored (relative to the packages dir when the
    /// paths share a prefix — portable if the checkout and target move together).
    pub stored: PathBuf,
    /// The canonical (absolute) target. Windows junctions cannot hold a relative path, so
    /// the junction fallback links to this instead of `stored`.
    #[cfg_attr(not(windows), allow(dead_code))]
    target: PathBuf,
}

/// What sits at a `.vaire/packages/<name>` entry right now.
#[derive(Debug, PartialEq, Eq)]
pub enum EntryState {
    /// Nothing there.
    Absent,
    /// A symlink whose target no longer exists — the one state discovery may replace.
    Broken,
    /// A resolvable symlink or a real directory. Never replaced automatically.
    Present,
}

pub fn entry_state(entry: &Path) -> EntryState {
    if entry.symlink_metadata().is_err() {
        return EntryState::Absent;
    }
    match std::fs::canonicalize(entry) {
        Ok(_) => EntryState::Present,
        Err(_) => EntryState::Broken,
    }
}

/// Validate and stage a link: canonicalize the target, require a package **declaring**
/// `name` (identity is declared, never path-derived), prepare `.vaire/packages/` (with the
/// derived-dir gitignore), and refuse a **real directory** at the entry — it may be
/// installed content. Nothing is written except the derived directories.
pub fn plan(root: &Path, name: &str, path: &Path) -> std::result::Result<LinkPlan, LinkError> {
    let target = std::fs::canonicalize(path).map_err(|e| LinkError::Target(e.to_string()))?;
    let target_manifest = target.join("knowledge.toml");
    if !target_manifest.is_file() {
        return Err(LinkError::Target(
            "not a package (no knowledge.toml)".to_string(),
        ));
    }
    let config = Config::load(&target_manifest).map_err(|e| LinkError::Target(e.to_string()))?;
    if config.name != name {
        return Err(LinkError::Target(format!(
            "that package declares name '{}', not '{name}' — identity is declared, never path-derived",
            config.name
        )));
    }

    let packages = Repo::prepare_packages_dir(root).map_err(|e| LinkError::Entry(e.to_string()))?;
    let derived = Repo::prepare_derived_dir(root).map_err(|e| LinkError::Entry(e.to_string()))?;
    Repo::ensure_derived_gitignore(&derived).map_err(|e| LinkError::Entry(e.to_string()))?;
    // Canonicalize so the relative computation sees the same prefix shape as the
    // (already canonical) target — e.g. macOS's /var → /private/var.
    let entry = packages.join(name);
    if let Ok(meta) = std::fs::symlink_metadata(&entry)
        && !meta.file_type().is_symlink()
    {
        return Err(LinkError::Entry(format!(
            "{} exists and is a real directory (not a link) — refusing to replace it",
            entry.display()
        )));
    }

    let stored = super::relative_to(&target, &packages).unwrap_or_else(|| target.clone());
    Ok(LinkPlan {
        entry,
        stored,
        target,
    })
}

/// Commit a staged link: create the symlink at a temporary name, then rename over the
/// entry — atomically replacing an existing symlink, so a reader never observes the entry
/// missing. Returns the target as written (the relative `stored` form, or the absolute
/// target when Windows had to fall back to a junction).
pub fn commit(plan: LinkPlan) -> Result<String> {
    let tmp = plan.entry.with_file_name(format!(
        ".{}.tmp-{}",
        plan.entry.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = remove_symlink(&tmp);
    let written = symlink_dir(&plan, &tmp)?;
    // Windows cannot rename over an existing directory symlink; clear it first there.
    #[cfg(windows)]
    let _ = remove_symlink(&plan.entry);
    if let Err(e) = std::fs::rename(&tmp, &plan.entry) {
        let _ = remove_symlink(&tmp);
        return Err(e.into());
    }
    Ok(written.display().to_string())
}

/// Withdraw an entry this run created — used when a link turns out to satisfy one
/// declarer at another's expense (`satisfy`'s conflict pass). Deliberately narrow: it
/// removes a **symlink**, never a real directory, so it can only ever undo something
/// `commit` wrote and never deletes content someone put there.
pub fn remove(entry: &Path) -> std::io::Result<()> {
    match entry.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => remove_symlink(entry),
        Ok(_) => Err(std::io::Error::other("entry is not a symlink")),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
fn symlink_dir<'a>(plan: &'a LinkPlan, link: &Path) -> std::io::Result<&'a Path> {
    std::os::unix::fs::symlink(&plan.stored, link)?;
    Ok(&plan.stored)
}

/// A directory symlink needs `SeCreateSymbolicLinkPrivilege` (admin, or Developer Mode).
/// Without it, fall back to a junction — no privilege needed, and the rest of vaire sees
/// it the same way (std reports a junction as a symlink, `remove_dir` removes it, and
/// `canonicalize` resolves through it). A junction must hold an absolute local path, so it
/// points at the canonical target rather than the relative `stored` form.
#[cfg(windows)]
fn symlink_dir<'a>(plan: &'a LinkPlan, link: &Path) -> std::io::Result<&'a Path> {
    /// `ERROR_PRIVILEGE_NOT_HELD`
    const PRIVILEGE_NOT_HELD: i32 = 1314;
    match std::os::windows::fs::symlink_dir(&plan.stored, link) {
        Ok(()) => Ok(&plan.stored),
        Err(e) if e.raw_os_error() == Some(PRIVILEGE_NOT_HELD) => {
            // Hand over the verbatim (`\\?\`) canonical path, not the stripped one:
            // `junction::create` runs `GetFullPathNameW`, which on a plain `C:\...` path
            // drops trailing dots and spaces (`pkg.` → `pkg`) and could aim the junction
            // at a different directory than the one `plan` validated. Verbatim paths pass
            // through unnormalized, and the crate strips the prefix itself.
            junction::create(&plan.target, link)?;
            // Belt and braces: refuse a junction that does not land on the validated target.
            if std::fs::canonicalize(link).ok().as_deref() != Some(plan.target.as_path()) {
                let _ = remove_symlink(link);
                return Err(std::io::Error::other(format!(
                    "junction at {} does not resolve to {}",
                    link.display(),
                    strip_verbatim(&plan.target).display()
                )));
            }
            Ok(strip_verbatim(&plan.target))
        }
        Err(e) => Err(e),
    }
}

/// `canonicalize` on Windows yields `\\?\C:\...`; report the plain `C:\...` form. Display
/// only — the junction itself is created from the verbatim path. UNC (`\\?\UNC\...`) is
/// left alone.
#[cfg(windows)]
fn strip_verbatim(path: &Path) -> &Path {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with(r"UNC\") => Path::new(rest),
        _ => path,
    }
}

#[cfg(unix)]
fn remove_symlink(link: &Path) -> std::io::Result<()> {
    std::fs::remove_file(link)
}

/// Windows directory symlinks are directory entries — `remove_file` cannot delete them.
#[cfg(windows)]
fn remove_symlink(link: &Path) -> std::io::Result<()> {
    std::fs::remove_dir(link)
}
