//! The data folder from before the rename to deskstream, moved once to the new name's place.

use std::io;
use std::path::Path;

/// The name the folders were made from before the rename.
pub(crate) const OLD_NAME: &str = "macstream";

/// Moves `old` to `new` when `old` exists and `new` does not, in one rename on the same volume,
/// so the identity and pairings move whole and two folders are never merged. When `new` turns
/// up anyway, another app starting at the same time moved it first.
pub(crate) fn move_data(old: &Path, new: &Path) -> io::Result<()> {
    if !old.try_exists()? || new.try_exists()? {
        return Ok(());
    }
    if let Some(parent) = new.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Err(error) = std::fs::rename(old, new) {
        return if new.try_exists()? {
            Ok(())
        } else {
            Err(error)
        };
    }
    // On Windows the old `zanotra\macstream` held only the data folder. Anything else in it
    // keeps it, and failing to remove it loses nothing.
    if let Some(parent) = old.parent()
        && parent.file_name().is_some_and(|name| name == OLD_NAME)
    {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::{Arc, Barrier};

    use super::*;

    fn old_data(root: &Path) -> std::path::PathBuf {
        let old = root.join("zanotra").join(OLD_NAME).join("data");
        fs::create_dir_all(old.join("host")).unwrap();
        fs::write(old.join("identity.key.der"), b"old key").unwrap();
        fs::write(old.join("host").join("paired-clients.json"), b"[]").unwrap();
        old
    }

    #[test]
    fn the_old_folder_moves_whole_and_its_empty_parent_goes() {
        let root = tempfile::tempdir().unwrap();
        let old = old_data(root.path());
        let new = root.path().join("zanotra").join("deskstream").join("data");
        move_data(&old, &new).unwrap();
        assert_eq!(fs::read(new.join("identity.key.der")).unwrap(), b"old key");
        assert!(new.join("host").join("paired-clients.json").exists());
        assert!(!root.path().join("zanotra").join(OLD_NAME).exists());
    }

    #[test]
    fn a_new_folder_already_there_is_kept_and_the_old_one_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let old = old_data(root.path());
        let new = root.path().join("new");
        fs::create_dir_all(&new).unwrap();
        fs::write(new.join("identity.key.der"), b"new key").unwrap();
        move_data(&old, &new).unwrap();
        assert_eq!(fs::read(new.join("identity.key.der")).unwrap(), b"new key");
        assert_eq!(fs::read(old.join("identity.key.der")).unwrap(), b"old key");
    }

    #[test]
    fn nothing_to_move_makes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let new = root.path().join("deskstream").join("data");
        move_data(&root.path().join(OLD_NAME), &new).unwrap();
        assert!(!new.exists());
        assert!(!root.path().join("deskstream").exists());
    }

    #[test]
    fn two_apps_starting_together_both_find_the_moved_folder() {
        for _ in 0..50 {
            let root = tempfile::tempdir().unwrap();
            let old = old_data(root.path());
            let new = root.path().join("deskstream").join("data");
            let start = Arc::new(Barrier::new(2));
            let apps: Vec<_> = (0..2)
                .map(|_| {
                    let (old, new, start) = (old.clone(), new.clone(), start.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        move_data(&old, &new)
                    })
                })
                .collect();
            for app in apps {
                app.join().unwrap().unwrap();
            }
            assert_eq!(fs::read(new.join("identity.key.der")).unwrap(), b"old key");
        }
    }
}
