//! Choosing and moving the sync folder.
//!
//! The index stores paths relative to the sync folder, so moving the folder (with its files and
//! their modified times) keeps everything in sync: nothing is uploaded or downloaded again.

use std::io;
use std::path::{Path, PathBuf};

/// What is in a folder the person picked.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct FolderInfo {
    pub exists: bool,
    /// Top-level entries, not counting hidden ones such as `.DS_Store`.
    pub items: u64,
}

/// Looks at `path` without changing anything.
pub fn folder_info(path: &Path) -> io::Result<FolderInfo> {
    if !path.exists() {
        return Ok(FolderInfo {
            exists: false,
            items: 0,
        });
    }
    if !path.is_dir() {
        return Err(io::Error::other("That is a file, not a folder."));
    }
    let items = std::fs::read_dir(path)?
        .filter_map(Result::ok)
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .count() as u64;
    Ok(FolderInfo {
        exists: true,
        items,
    })
}

/// The absolute form of `p`, resolving symlinks in the part that exists.
pub fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    // Walk up to the first part that exists, canonicalise it, then add the rest back.
    let mut tail = vec![];
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

/// Refuses folders that would sync far more than intended or fight with the app's own files.
pub fn check_root(root: &Path, home: Option<&Path>, data_dir: &Path) -> Result<(), String> {
    if root.as_os_str().is_empty() || !root.is_absolute() {
        return Err("Pick a full folder path.".into());
    }
    let r = resolve(root);
    if r.parent().is_none() {
        return Err("Pick a folder, not the whole disk.".into());
    }
    if home.is_some_and(|h| resolve(h) == r) {
        return Err("Pick a folder inside your home folder, not the home folder itself.".into());
    }
    let d = resolve(data_dir);
    if r.starts_with(&d) || d.starts_with(&r) {
        return Err("That folder holds the app's own data. Pick another one.".into());
    }
    Ok(())
}

/// Checks that `new` can take over from `old`: a different place, not inside each other,
/// and empty (or not there yet).
pub fn check_move(old: &Path, new: &Path) -> Result<(), String> {
    let (o, n) = (resolve(old), resolve(new));
    if o == n {
        return Err("That is already the sync folder.".into());
    }
    if n.starts_with(&o) {
        return Err("The new folder can't be inside the current sync folder.".into());
    }
    if o.starts_with(&n) {
        return Err("The new folder can't contain the current sync folder.".into());
    }
    match folder_info(new) {
        Ok(i) if i.items > 0 => {
            Err("Pick an empty folder (or a new one). This one already has files.".into())
        }
        Ok(_) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Moves everything from `old` into `new` (which must pass [`check_move`]). Same disk: one
/// rename. Another disk: copy (keeping modified times), then remove the old folder.
pub fn move_root(old: &Path, new: &Path) -> io::Result<()> {
    if !old.exists() {
        std::fs::create_dir_all(new)?;
        return Ok(());
    }
    if new.exists() {
        // Empty apart from hidden files such as .DS_Store: clear it so the rename can land.
        std::fs::remove_dir_all(new)?;
    }
    if let Some(parent) = new.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(old, new).is_ok() {
        return Ok(());
    }
    if let Err(e) = copy_tree(old, new) {
        // Leave the old folder as it was; drop the half-made copy.
        let _ = std::fs::remove_dir_all(new);
        return Err(e);
    }
    std::fs::remove_dir_all(old)
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dest = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&src, &dest)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dest)?;
            // The index compares modified times; keep them so nothing looks edited.
            let modified = entry.metadata()?.modified()?;
            std::fs::File::options()
                .write(true)
                .open(&dest)?
                .set_modified(modified)?;
        }
        // Symlinks are skipped, like the scanner does.
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("classets-relocate-{}", crate::random_hex(6)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn moves_files_and_keeps_modified_times() {
        let base = tmp();
        let old = base.join("old");
        std::fs::create_dir_all(old.join("Photos")).unwrap();
        std::fs::write(old.join("Photos/a.jpg"), b"abc").unwrap();
        let before = std::fs::metadata(old.join("Photos/a.jpg"))
            .unwrap()
            .modified()
            .unwrap();

        let new = base.join("nested/new");
        check_move(&old, &new).unwrap();
        move_root(&old, &new).unwrap();
        assert!(!old.exists());
        assert_eq!(std::fs::read(new.join("Photos/a.jpg")).unwrap(), b"abc");
        assert_eq!(
            std::fs::metadata(new.join("Photos/a.jpg"))
                .unwrap()
                .modified()
                .unwrap(),
            before
        );

        // Copy path (as used across disks) keeps times too.
        let copy = base.join("copy");
        copy_tree(&new, &copy).unwrap();
        assert_eq!(
            std::fs::metadata(copy.join("Photos/a.jpg"))
                .unwrap()
                .modified()
                .unwrap(),
            before
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn refuses_bad_targets() {
        let base = tmp();
        let old = base.join("Classets");
        std::fs::create_dir_all(&old).unwrap();
        assert!(check_move(&old, &old).is_err());
        assert!(check_move(&old, &old.join("inside")).is_err());
        assert!(check_move(&old.join("x"), &old).is_err());
        let full = base.join("full");
        std::fs::create_dir_all(&full).unwrap();
        std::fs::write(full.join("keep.txt"), b"x").unwrap();
        assert!(check_move(&old, &full).is_err());
        // Hidden files only (e.g. .DS_Store) count as empty.
        let hidden = base.join("hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join(".DS_Store"), b"x").unwrap();
        assert!(check_move(&old, &hidden).is_ok());

        let data = base.join("data");
        assert!(check_root(Path::new("/"), None, &data).is_err());
        assert!(check_root(&base, Some(&base), &data).is_err());
        assert!(check_root(&data.join("files"), None, &data).is_err());
        assert!(check_root(Path::new("relative"), None, &data).is_err());
        assert!(check_root(&old, Some(&base), &data).is_ok());
        assert_eq!(
            folder_info(&full).unwrap(),
            FolderInfo {
                exists: true,
                items: 1
            }
        );
        assert_eq!(folder_info(&hidden).unwrap().items, 0);
        assert!(!folder_info(&base.join("nope")).unwrap().exists);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
