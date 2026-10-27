//! Writes under `.looka/` stay inside the repository: a `.looka` symlink committed in a cloned repo (or one inside it,
//! such as `.looka/evidence`) would otherwise send lkc's state, evidence and logs wherever it points.

use std::path::{Path, PathBuf};

/// `root/.looka/<rel>`, created if needed. Refuses when `.looka` or any part of `rel` that already exists is a symlink.
// ponytail: checks then creates, so a symlink swapped in between still wins; the threat is a committed link, not a race
pub fn looka_dir(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut p = root.join(".looka");
    let mut rest = Path::new(rel).components();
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
