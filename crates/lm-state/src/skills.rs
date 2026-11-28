//! Per-prompt snapshots. Only the resolved bundles, never their host parents,
//! are exposed to the guest. All source traversal below a root is fd-relative.
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

use lm_core::{Cancellation, Error, Result};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::config::ConfigPaths;

#[cfg(test)]
mod tests;

pub const GUEST_ROOT: &str = "/skills";
const MAX_SKILLS: usize = 128;
const MAX_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 32;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MANIFEST: u64 = 256 * 1024;
const MAX_HEADER: usize = 16 * 1024;
const MANIFEST: &str = "SKILL.md";
const OPEN: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);
const OPEN_DIR: OFlags = OPEN.union(OFlags::DIRECTORY);

#[derive(Debug, Serialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: String,
}

#[derive(Debug)]
pub struct PreparedSkills {
    _private_parent: TempDir,
    directory: PathBuf,
    catalog: Vec<Skill>,
}

impl PreparedSkills {
    pub fn directory(&self) -> &Path {
        &self.directory
    }
    pub fn catalog(&self) -> &[Skill] {
        &self.catalog
    }
}

fn invalid(path: &Path, message: impl std::fmt::Display) -> Error {
    Error::Message(format!("invalid skill at {}: {message}", path.display()))
}

/// Missing directories are normal, but a symlink or malformed winner is an error.
pub async fn prepare(
    paths: &ConfigPaths,
    workspace: &Path,
    cancellation: &Cancellation,
) -> Result<Option<PreparedSkills>> {
    let paths = paths.clone();
    let workspace = workspace.to_owned();
    let worker_cancel = cancellation.clone();
    // Await the worker even on interruption so its partial snapshot is cleaned up.
    let result = tokio::task::spawn_blocking(move || {
        prepare_in(&paths, &workspace, &std::env::temp_dir(), &worker_cancel)
    })
    .await
    .map_err(|e| Error::Message(format!("skill preparation worker failed: {e}")))?;
    check_cancel(cancellation)?;
    result
}

fn check_cancel(cancellation: &Cancellation) -> Result<()> {
    if cancellation.is_cancelled() {
        Err(Error::Interrupted)
    } else {
        Ok(())
    }
}

fn prepare_in(
    paths: &ConfigPaths,
    workspace: &Path,
    tmp: &Path,
    cancellation: &Cancellation,
) -> Result<Option<PreparedSkills>> {
    check_cancel(cancellation)?;
    let global = paths
        .global
        .parent()
        .ok_or_else(|| invalid(&paths.global, "missing config directory"))?;
    let mut winners = BTreeMap::new();
    discover(
        &workspace.join(".agents"),
        OPEN_DIR,
        &mut winners,
        cancellation,
    )?;
    // The user-configured parent can link to a dotfiles directory. Its `skills`
    // child and all bundle entries still use NOFOLLOW, just like project skills.
    discover(
        global,
        OPEN_DIR - OFlags::NOFOLLOW,
        &mut winners,
        cancellation,
    )?;
    if winners.is_empty() {
        return Ok(None);
    }

    // Microsandbox refuses bind paths containing symlinks. Create the private
    // parent using the same resolved TMPDIR checked against the workspace.
    let canonical = |p: &Path| p.canonicalize().map_err(|e| Error::io("resolve", p, e));
    let tmp = canonical(tmp)?;
    if tmp.starts_with(canonical(workspace)?) {
        return Err(invalid(
            &tmp,
            "use a TMPDIR outside the workspace for the skill snapshot",
        ));
    }
    let private_parent = tempfile::Builder::new()
        .prefix("lm-skills-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(&tmp)
        .map_err(|e| Error::io("create skill snapshot in", &tmp, e))?;
    let directory = private_parent.path().join("skills");
    create_guest_dir(&directory)?;
    let mut catalog = Vec::with_capacity(winners.len());
    let mut budget = Budget {
        entries: MAX_ENTRIES,
        bytes: MAX_BYTES,
    };
    for (name, (source, path)) in winners {
        let dest = directory.join(&name);
        copy_dir(&source, &path, &dest, &mut budget, 0, cancellation)?;
        let manifest = path.join(MANIFEST);
        let text =
            fs::read_to_string(dest.join(MANIFEST)).map_err(|e| Error::io("read", &manifest, e))?;
        let description = parse(&text, &name).map_err(|e| invalid(&manifest, e))?;
        catalog.push(Skill {
            path: format!("{GUEST_ROOT}/{name}/{MANIFEST}"),
            name,
            description,
        });
    }
    Ok(Some(PreparedSkills {
        _private_parent: private_parent,
        directory,
        catalog,
    }))
}

fn discover(
    parent: &Path,
    parent_flags: OFlags,
    winners: &mut BTreeMap<String, (File, PathBuf)>,
    cancellation: &Cancellation,
) -> Result<()> {
    let root = parent.join("skills");
    let optional_dir = |result: rustix::io::Result<_>, path: &Path| match result {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(Error::io("open skill directory", path, e.into())),
    };

    let Some(parent_fd) = optional_dir(
        rustix::fs::open(parent, parent_flags, Mode::empty()),
        parent,
    )?
    else {
        return Ok(());
    };
    let Some(dir) = optional_dir(openat(&parent_fd, "skills", OPEN_DIR, Mode::empty()), &root)?
    else {
        return Ok(());
    };
    visit(&dir, &root, cancellation, |name, path, kind| {
        if name.to_str().is_some_and(|n| winners.contains_key(n)) {
            return Ok(());
        }
        if kind == FileType::Symlink {
            return Err(invalid(path, "symlinked skill directories are not allowed"));
        }
        if kind != FileType::Directory {
            return Ok(());
        }
        let bundle = open_child(&dir, name, OPEN_DIR, path)?;
        if !has_manifest(&bundle, path, MAX_ENTRIES, cancellation)? {
            return Ok(());
        }
        let name = name
            .to_str()
            .filter(|n| valid_name(n))
            .ok_or_else(|| invalid(path, "invalid skill directory name"))?;
        if winners.len() >= MAX_SKILLS {
            return Err(invalid(path, "too many skills (maximum 128)"));
        }
        winners.insert(name.to_owned(), (bundle, path.to_owned()));
        Ok(())
    })
}

fn count_entry(remaining: &mut usize, path: &Path) -> Result<()> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or_else(|| invalid(path, "skill snapshot entry limit exceeded"))?;
    Ok(())
}

fn has_manifest(
    bundle: &File,
    path: &Path,
    mut remaining: usize,
    cancellation: &Cancellation,
) -> Result<bool> {
    // Skip unrelated directories without listing their contents. A successful
    // lookup alone doesn't prove the spelling on a case-insensitive volume.
    let stat = match statat(bundle, MANIFEST, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        Err(e) => return Err(Error::io("inspect", path.join(MANIFEST), e.into())),
    };
    let entries = Dir::read_from(bundle).map_err(|e| Error::io("list", path, e.into()))?;
    for entry in entries {
        check_cancel(cancellation)?;
        let entry = entry.map_err(|e| Error::io("list", path, e.into()))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        count_entry(&mut remaining, path)?;
        if name == MANIFEST.as_bytes() {
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(invalid(&path.join(MANIFEST), "expected a regular file"));
            }
            return Ok(true);
        }
    }
    Ok(false)
}

fn valid_name(n: &str) -> bool {
    (1..=64).contains(&n.len())
        && !n.starts_with('-')
        && !n.ends_with('-')
        && !n.contains("--")
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn open_child(dir: &File, name: &OsStr, flags: OFlags, path: &Path) -> Result<File> {
    openat(dir, name, flags, Mode::empty())
        .map(File::from)
        .map_err(|e| Error::io("open", path, e.into()))
}

fn visit(
    dir: &File,
    path: &Path,
    cancellation: &Cancellation,
    mut f: impl FnMut(&OsStr, &Path, FileType) -> Result<()>,
) -> Result<()> {
    let entries = Dir::read_from(dir).map_err(|e| Error::io("list", path, e.into()))?;
    for entry in entries {
        check_cancel(cancellation)?;
        let entry = entry.map_err(|e| Error::io("list", path, e.into()))?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let child = path.join(name);
        let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| Error::io("inspect", &child, e.into()))?;
        f(name, &child, FileType::from_raw_mode(stat.st_mode))?;
    }
    Ok(())
}

struct Budget {
    entries: usize,
    bytes: u64,
}

fn create_guest_dir(dest: &Path) -> Result<()> {
    fs::create_dir(dest).map_err(|e| Error::io("create", dest, e))?;
    // Override the host umask inside the private parent for non-root guests.
    fs::set_permissions(dest, Permissions::from_mode(0o755))
        .map_err(|e| Error::io("set permissions on", dest, e))
}

fn copy_dir(
    dir: &File,
    path: &Path,
    dest: &Path,
    budget: &mut Budget,
    depth: usize,
    cancellation: &Cancellation,
) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid(path, "skill directory nesting limit exceeded"));
    }
    create_guest_dir(dest)?;
    let mut copied_manifest = false;
    visit(dir, path, cancellation, |name, child, kind| {
        count_entry(&mut budget.entries, child)?;
        let dst = dest.join(name);
        match kind {
            FileType::Directory => copy_dir(
                &open_child(dir, name, OPEN_DIR, child)?,
                child,
                &dst,
                budget,
                depth + 1,
                cancellation,
            ),
            FileType::RegularFile => {
                let mut src = open_child(dir, name, OPEN, child)?;
                let meta = src.metadata().map_err(|e| Error::io("inspect", child, e))?;
                let limit = if depth == 0 && name == MANIFEST {
                    copied_manifest = true;
                    budget.bytes.min(MAX_MANIFEST)
                } else {
                    budget.bytes
                };
                if !meta.is_file() {
                    return Err(invalid(child, "expected a regular file"));
                }
                if meta.len() > limit {
                    return Err(invalid(
                        child,
                        format!("skill size limit exceeded ({limit} bytes available)"),
                    ));
                }
                let mut out = File::create_new(&dst).map_err(|e| Error::io("create", &dst, e))?;
                // Bound growth after stat and work between cancellation checks.
                let mut n = 0;
                while n <= limit {
                    check_cancel(cancellation)?;
                    let chunk = (limit + 1 - n).min(256 * 1024);
                    let copied = io::copy(&mut src.by_ref().take(chunk), &mut out)
                        .map_err(|e| Error::io("stage", child, e))?;
                    n += copied;
                    if copied < chunk {
                        break;
                    }
                }
                if n > limit {
                    return Err(invalid(child, "skill size limit exceeded"));
                }
                budget.bytes -= n;
                // The guest user need not match the host owner or group.
                let mode = if meta.permissions().mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                out.set_permissions(Permissions::from_mode(mode))
                    .map_err(|e| Error::io("set permissions on", &dst, e))
            }
            _ => Err(invalid(
                child,
                "symlinks and special files are not allowed in skills",
            )),
        }
    })?;
    // A rename after discovery must not turn a staged resource into the manifest.
    if depth == 0 && !copied_manifest {
        return Err(invalid(&path.join(MANIFEST), "missing from skill snapshot"));
    }
    Ok(())
}

fn parse(text: &str, name: &str) -> std::result::Result<String, String> {
    #[derive(Deserialize)]
    struct Header {
        name: String,
        description: String,
    }
    let (opening, rest) = text.split_once('\n').ok_or("missing YAML frontmatter")?;
    if opening.trim_end() != "---" {
        return Err("missing opening YAML frontmatter delimiter".into());
    }
    let lines = rest.split_inclusive('\n');
    let mut end = 0;
    for line in lines {
        if line.trim_end() == "---" {
            let options = serde_saphyr::options! { no_schema: true, strict_booleans: true };
            let meta: Header = serde_saphyr::from_str_with_options(&rest[..end], options)
                .map_err(|e| format!("invalid YAML frontmatter: {e}"))?;
            if meta.name != name {
                return Err("frontmatter name must match the skill directory".into());
            }
            if meta.description.trim().is_empty() || meta.description.chars().count() > 1024 {
                return Err("description must contain 1–1024 characters and not be blank".into());
            }
            return Ok(meta.description);
        }
        end += line.len();
        if end > MAX_HEADER {
            return Err("frontmatter exceeds 16 KiB".into());
        }
    }
    Err("missing closing YAML frontmatter delimiter".into())
}
