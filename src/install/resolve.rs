//! Where a path lies on disk once the symbolic links among its ancestors are
//! resolved.
//!
//! `install` never follows a symbolic link at a location itself (a Skill
//! directory, an instruction file, or a Skills directory), but every write
//! below a path follows the symbolic links among its ancestors, such as
//! `~/.claude` linked into a dotfiles repository. Resolved forms tell where a
//! write really lands (never inside the Collection, never inside another
//! Destination's location) and whether two spellings name the same place.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// `path` with the symbolic links among its existing ancestors resolved:
/// the deepest existing ancestor of its parent, canonicalised, joined with
/// the remaining components. The last component is kept as is, never
/// followed.
///
/// # Errors
///
/// Returns an error when `path` is relative or has a `..` component, when
/// an ancestor is a symbolic link that points nowhere, or when an existing
/// ancestor cannot be canonicalised (it is not a directory, or cannot be
/// read).
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not an absolute path without `..` components",
                path.display()
            ),
        ));
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        // The filesystem root.
        return Ok(path.to_path_buf());
    };
    for ancestor in parent.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(resolved) => {
                let rest = parent.strip_prefix(ancestor).map_err(io::Error::other)?;
                let mut resolved = resolved;
                if !rest.as_os_str().is_empty() {
                    resolved.push(rest);
                }
                resolved.push(name);
                return Ok(resolved);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if fs::symlink_metadata(ancestor).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "{} is a symbolic link to nothing, or to a path through one",
                            ancestor.display()
                        ),
                    ));
                }
            }
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("cannot resolve {}: {err}", ancestor.display()),
                ));
            }
        }
    }
    // Unreachable in practice: the root always exists.
    Ok(path.to_path_buf())
}

/// How the resolved path `path` lies relative to the resolved path `other`:
/// `"is"`, `"is inside"`, `"contains"`, or `None` when they are unrelated.
#[must_use]
pub fn relation(path: &Path, other: &Path) -> Option<&'static str> {
    if path == other {
        Some("is")
    } else if path.starts_with(other) {
        Some("is inside")
    } else if other.starts_with(path) {
        Some("contains")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    fn canonical_tempdir() -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        (dir, root)
    }

    #[test]
    fn resolves_symbolic_links_among_existing_ancestors() {
        let (_dir, root) = canonical_tempdir();
        fs::create_dir_all(root.join("real/agent")).unwrap();
        symlink(root.join("real"), root.join("link")).unwrap();
        assert_eq!(
            resolve(&root.join("link/agent/skills")).unwrap(),
            root.join("real/agent/skills")
        );
        // Missing components are appended as they are.
        assert_eq!(
            resolve(&root.join("link/missing/deeper/skills")).unwrap(),
            root.join("real/missing/deeper/skills")
        );
        // A path without symbolic links resolves to itself.
        assert_eq!(
            resolve(&root.join("real/agent/AGENTS.md")).unwrap(),
            root.join("real/agent/AGENTS.md")
        );
        assert_eq!(resolve(Path::new("/")).unwrap(), PathBuf::from("/"));
    }

    #[test]
    fn never_follows_the_last_component() {
        let (_dir, root) = canonical_tempdir();
        fs::create_dir(root.join("elsewhere")).unwrap();
        symlink(root.join("elsewhere"), root.join("skills")).unwrap();
        assert_eq!(resolve(&root.join("skills")).unwrap(), root.join("skills"));
    }

    #[test]
    fn refuses_relative_paths_traversal_and_dangling_links() {
        let (_dir, root) = canonical_tempdir();
        for path in [PathBuf::from("relative/skills"), root.join("a/../skills")] {
            let err = resolve(&path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{path:?}");
        }
        symlink(root.join("nowhere"), root.join("dangling")).unwrap();
        let err = resolve(&root.join("dangling/skills")).unwrap_err();
        assert!(
            err.to_string().contains("symbolic link to nothing"),
            "{err}"
        );
        fs::write(root.join("file"), "").unwrap();
        assert!(resolve(&root.join("file/skills/x")).is_err());
    }

    #[test]
    fn relations_compare_whole_components() {
        let path = |raw| PathBuf::from(raw);
        assert_eq!(relation(&path("/a/b"), &path("/a/b")), Some("is"));
        assert_eq!(relation(&path("/a/b/c"), &path("/a/b")), Some("is inside"));
        assert_eq!(relation(&path("/a"), &path("/a/b")), Some("contains"));
        assert_eq!(relation(&path("/a/bc"), &path("/a/b")), None);
        assert_eq!(relation(&path("/a/b"), &path("/a/c")), None);
    }
}
