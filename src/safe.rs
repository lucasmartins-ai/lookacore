//! Writes under `.looka/` stay inside the repository: a `.looka` symlink committed in a cloned repo (or one inside it,
//! such as `.looka/evidence` or `.looka/gate.json`) would otherwise send lkc's state, evidence and logs wherever it points.

use std::path::{Component, Path, PathBuf};

/// `root/.looka/<rel>`, created if needed. Refuses when `.looka` or any part of `rel` that already exists is a symlink,
/// and any `rel` that isn't plain names: `..` would climb out of `.looka` and an absolute path would replace it.
// ponytail: checks then creates, so a symlink swapped in between still wins; the threat is a committed link, not a race
pub fn looka_dir(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut rest = Path::new(rel).components();
    if !rest.clone().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("{rel}: not a plain path under .looka"));
    }
    let mut p = root.join(".looka");
    loop {
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => return Err(format!("{} is a symlink; remove it so lkc writes stay in the repo", p.display())),
            Ok(_) => {}
            // one level at a time: every parent was just checked, so this never creates through a link
            Err(_) => std::fs::create_dir_all(&p).map_err(|e| format!("could not create {}: {e}", p.display()))?,
        }
        match rest.next() {
            Some(c) => p.push(c),
            None => return Ok(p),
        }
    }
}

/// `fs::write` for a file under `.looka/` (whose dirs `looka_dir` checked) that refuses a symlink at the file itself,
/// such as a committed `.looka/gate.json -> ~/.zshrc`.
pub fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let open = std::fs::OpenOptions::new().write(true).create(true).truncate(true).custom_flags(libc::O_NOFOLLOW).open(path);
    match open {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(format!("{} is a symlink; remove it so lkc writes stay in the repo", path.display())),
        Err(e) => Err(format!("could not write {}: {e}", path.display())),
        Ok(mut f) => f.write_all(bytes).map_err(|e| format!("could not write {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (repo root, an empty dir outside it)
    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("lkc-safe-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, outside) = (base.join("repo"), base.join("outside"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        (root, outside)
    }

    #[test]
    fn looka_dir_takes_plain_relative_paths_only() {
        let (root, outside) = dirs("plain");
        // a workflow matrix value such as `x/../../../outside` becomes part of rel in `lkc ci`
        let abs = outside.join("abs").display().to_string();
        for rel in ["..", "x/../../../outside", abs.as_str(), "./x"] {
            let e = looka_dir(&root, rel).unwrap_err();
            assert_eq!(e, format!("{rel}: not a plain path under .looka"));
        }
        assert!(!root.join(".looka").exists(), "a refused rel creates nothing");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing created outside the repo");
        assert_eq!(looka_dir(&root, "ci/abc/test").unwrap(), root.join(".looka/ci/abc/test"));
        assert!(root.join(".looka/ci/abc/test").is_dir());
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn looka_dir_refuses_an_inner_dir_link() {
        let (root, outside) = dirs("inner");
        std::fs::create_dir_all(root.join(".looka")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(".looka/evidence")).unwrap();
        for rel in ["evidence", "evidence/sub"] {
            let e = looka_dir(&root, rel).unwrap_err();
            assert!(e.ends_with(".looka/evidence is a symlink; remove it so lkc writes stay in the repo"), "{e}");
        }
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing created through the link");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn write_refuses_a_dangling_final_link() {
        let (root, outside) = dirs("dangling");
        let dir = looka_dir(&root, "").unwrap();
        std::os::unix::fs::symlink(outside.join("planted"), dir.join("gate.json")).unwrap();
        let e = write(&dir.join("gate.json"), b"{}").unwrap_err();
        assert!(e.ends_with(".looka/gate.json is a symlink; remove it so lkc writes stay in the repo"), "{e}");
        assert!(!outside.join("planted").exists(), "nothing created at the link's target");
        write(&dir.join("state.json"), b"{}").unwrap();
        assert_eq!(std::fs::read(dir.join("state.json")).unwrap(), b"{}");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }
}
