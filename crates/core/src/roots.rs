//! Where each Classets folder lives on this computer.
//!
//! Everything sits in the main sync folder, except top-level Classets folders the person linked
//! to another place on disk (any drive). Paths in the index stay Classets paths
//! (`Invoices/2026/a.pdf`); only the mapping to disk changes, so linking an existing folder or
//! unlinking it never re-uploads anything.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::scan::{self, Known, ScanResult, abs_path, rel_path};

/// A top-level Classets folder kept somewhere other than the main sync folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Link {
    /// Top-level Classets folder name (no `/`).
    pub folder: String,
    /// Folder on this computer that holds it.
    pub path: PathBuf,
}

/// The main sync folder plus linked folders, and folders this computer leaves out.
#[derive(Debug, Clone, Default)]
pub struct Roots {
    main: PathBuf,
    links: Vec<Link>,
    excluded: HashSet<String>,
}

/// First segment of a Classets path.
pub fn top(path: &str) -> &str {
    path.split('/').next().unwrap_or(path)
}

impl Roots {
    pub fn new(
        main: PathBuf,
        links: Vec<Link>,
        excluded: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            main,
            links,
            excluded: excluded.into_iter().collect(),
        }
    }

    pub fn main(&self) -> &Path {
        &self.main
    }

    pub fn links(&self) -> &[Link] {
        &self.links
    }

    fn link_of(&self, path: &str) -> Option<&Link> {
        let t = top(path);
        self.links.iter().find(|l| l.folder == t)
    }

    /// True when this computer keeps `path` (not in a folder left out here).
    pub fn includes(&self, path: &str) -> bool {
        !self.excluded.contains(top(path))
    }

    /// True when `path` is in a linked folder whose place on disk isn't there (a drive that
    /// isn't plugged in). Such files are neither deleted nor downloaded until it is back.
    pub fn offline(&self, path: &str) -> bool {
        self.link_of(path).is_some_and(|l| !l.path.is_dir())
    }

    /// Where a Classets path lives on disk.
    pub fn abs(&self, path: &str) -> PathBuf {
        match self.link_of(path) {
            Some(l) => {
                let rest = path.split_once('/').map(|(_, r)| r).unwrap_or("");
                abs_path(&l.path, rest)
            }
            None => abs_path(&self.main, path),
        }
    }

    /// The Classets path of a file on disk, `None` when it is not in any synced folder.
    pub fn rel(&self, full: &Path) -> Option<String> {
        // Longest local path first, in case a link sits inside the main folder's parent.
        let mut links: Vec<&Link> = self.links.iter().collect();
        links.sort_by_key(|l| std::cmp::Reverse(l.path.as_os_str().len()));
        for l in links {
            if full == l.path {
                return Some(l.folder.clone());
            }
            if let Some(rest) = rel_path(&l.path, full) {
                return Some(format!("{}/{rest}", l.folder));
            }
        }
        let rel = rel_path(&self.main, full)?;
        // A folder of the same name in the main folder is not the linked one.
        if self.link_of(&rel).is_some() {
            return None;
        }
        Some(rel)
    }

    /// Every folder to watch: the main one and each link.
    pub fn dirs(&self) -> Vec<PathBuf> {
        let mut v = vec![self.main.clone()];
        v.extend(self.links.iter().map(|l| l.path.clone()));
        v
    }

    /// Scans the main folder (minus linked or left-out folders) and every linked folder.
    pub fn scan(&self, known: &HashMap<String, Known>) -> ScanResult {
        let mut out = scan::scan(&self.main, known);
        out.files
            .retain(|f| self.link_of(&f.path).is_none() && self.includes(&f.path));
        for l in &self.links {
            let prefix = format!("{}/", l.folder);
            let sub: HashMap<String, Known> = known
                .iter()
                .filter_map(|(k, v)| k.strip_prefix(&prefix).map(|r| (r.to_string(), v.clone())))
                .collect();
            let mut r = scan::scan(&l.path, &sub);
            for f in &mut r.files {
                f.path = format!("{prefix}{}", f.path);
            }
            out.files.extend(r.files);
            out.errors.extend(r.errors);
        }
        out.files.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }
}

/// A valid top-level Classets folder name, or why not.
pub fn check_name(name: &str) -> Result<(), String> {
    let n = name.trim();
    if n.is_empty() {
        return Err("Give the folder a name.".into());
    }
    if n.contains('/') || n.contains('\\') {
        return Err("A folder name can't contain / or \\.".into());
    }
    if n.starts_with('.') || n == ".." || scan::skipped(n, true) {
        return Err("That name is skipped by sync. Pick another one.".into());
    }
    if n.chars().count() > 120 {
        return Err("That name is too long.".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_linked_and_main_paths() {
        let r = Roots::new(
            "/u/Classets".into(),
            vec![Link {
                folder: "Invoices".into(),
                path: "/Volumes/Data/Bills".into(),
            }],
            ["Old".to_string()],
        );
        assert_eq!(
            r.abs("Invoices/2026/a.pdf"),
            Path::new("/Volumes/Data/Bills/2026/a.pdf")
        );
        assert_eq!(
            r.abs("My files/x.txt"),
            Path::new("/u/Classets/My files/x.txt")
        );
        assert_eq!(
            r.rel(Path::new("/Volumes/Data/Bills/2026/a.pdf"))
                .as_deref(),
            Some("Invoices/2026/a.pdf")
        );
        assert_eq!(
            r.rel(Path::new("/u/Classets/My files/x.txt")).as_deref(),
            Some("My files/x.txt")
        );
        // The main folder's own "Invoices" is not the linked one.
        assert_eq!(r.rel(Path::new("/u/Classets/Invoices/a.pdf")), None);
        assert!(!r.includes("Old/a.txt"));
        assert!(r.includes("Invoices/a"));
    }

    #[test]
    fn scans_links_with_prefix() {
        let main = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(main.path().join("My files")).unwrap();
        std::fs::write(main.path().join("My files/a.txt"), b"a").unwrap();
        std::fs::create_dir_all(main.path().join("Bills")).unwrap();
        std::fs::write(main.path().join("Bills/stale.txt"), b"x").unwrap();
        std::fs::create_dir_all(other.path().join("2026")).unwrap();
        std::fs::write(other.path().join("2026/b.pdf"), b"b").unwrap();
        let r = Roots::new(
            main.path().into(),
            vec![Link {
                folder: "Bills".into(),
                path: other.path().into(),
            }],
            [],
        );
        let s = r.scan(&HashMap::new());
        let paths: Vec<&str> = s.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["Bills/2026/b.pdf", "My files/a.txt"]);
        assert!(check_name("Bills").is_ok());
        assert!(check_name("a/b").is_err());
        assert!(check_name(".hidden").is_err());
        assert!(check_name("node_modules").is_err());
    }
}
