//! Objects of Git that came from elsewhere since the repository was written to the disk.
//!
//! They are written in `.kleya/new/`, like a tree, and each gets its name with one rename. Nothing
//! needs them before the refs that follow them, and Git finds a pack by its index, which comes
//! last. One that is there already stays: its name says what is in it.

use super::{
    disk::{at, is_replaced, Disk, OWN_DIR},
    place::{kind_of, Ahead, Placing, TreePlan},
};
use crate::contributions::apply::GIT_DIR;
use space_core::{local_copy::Noted, Result};
use space_nfs::{crash_point, limits::PACK_BEGIN_BYTES_MIN, DiskTree, SpaceVfs, WrittenFile};
use std::{io::Read as _, path::Path, sync::atomic::Ordering};

const NEW_OBJECTS: &str = "new/objects";
/// Git gives this name, and six more letters, to a pack that it is receiving.
const TMP_PACK: &str = "tmp_pack_";

/// What the disk lacks. The files get the time `now_ns`: `git gc` deletes old objects that no ref
/// leads to, and the refs of these come later.
pub fn missing_objects(vfs: &SpaceVfs, now_ns: u64) -> Result<TreePlan> {
    let mut files = vfs.objects_not_on_disk()?;
    for file in &mut files {
        file.inode.mtime_ns = now_ns;
    }
    Ok(TreePlan::of_files(DiskTree::Repository, files))
}

/// Where the object with this number in its plan is until it has its name.
fn place_of(number: usize) -> String {
    format!("{OWN_DIR}/{NEW_OBJECTS}/{number}")
}

impl Placing<'_> {
    /// Write the objects of `plan` where Git does not look for them.
    pub fn write_objects(&self, plan: &TreePlan) -> Result<()> {
        self.clear_new()?;
        self.create_dirs(&place_of(0))?;
        let mut ahead = Ahead::new(plan);
        for (number, file) in plan.files.iter().enumerate() {
            self.stop.check((self.clock)())?;
            if !kind_of(file).is_dir() {
                self.write_one(&place_of(number), (number, file), &mut ahead)?;
            }
            self.progress.files.fetch_add(1, Ordering::Relaxed);
        }
        crash_point();
        Ok(())
    }

    /// Give the objects of `plan` their names, and note them. No pass may run meanwhile. If the
    /// daemon ends in between, the next pass finds them with the content that the store has.
    pub fn show_objects(&self, plan: &TreePlan) -> Result<()> {
        let mut shown = Vec::with_capacity(plan.files.len());
        // A directory comes before what is in it.
        let is_index = |path: &str| Path::new(path).extension().is_some_and(|end| end == "idx");
        let mut files: Vec<_> = plan.files.iter().enumerate().collect();
        files.sort_by_key(|(_, file)| is_index(&file.path));
        for (number, file) in files {
            let path = format!("{}/{}", plan.tree.path(), file.path);
            if self.look_at(&path)?.is_some() {
                continue;
            }
            let there = if kind_of(file).is_dir() {
                let made = self.disk.ensure_dir(&path);
                made.and_then(|()| self.disk.set_dir_mode(&path, file.inode.mode))
            } else {
                self.show_object(&place_of(number), &path)
            };
            there.map_err(|err| at("show", &path, &err))?;
            shown.push((file, path));
        }
        crash_point();
        let mut notes = Vec::with_capacity(shown.len());
        for (file, path) in shown {
            // Git can have packed and deleted it by now.
            let seen = self.look_at(&path)?;
            if let Some(seen) = seen.filter(|seen| seen.state.kind == kind_of(file)) {
                notes.push(WrittenFile {
                    path: file.path.clone(),
                    ino: file.inode.ino,
                    content_ns: file.inode.content_ns,
                    noted: Noted {
                        state: seen.state,
                        is_settled: false,
                    },
                });
            }
        }
        self.vfs.note_written(&plan.tree, &notes)
    }

    /// Give the object at `from` its name `path`. Git deletes the directory of objects that it has
    /// all packed, so that can be gone although the store has noted it.
    fn show_object(&self, from: &str, path: &str) -> std::io::Result<()> {
        match self.disk.rename(from, path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
                self.disk.ensure_dir(dir)?;
                self.disk.rename(from, path)
            }
            shown => shown,
        }
    }
}

/// Delete the unfinished packs on the disk that begin with `begin`, or with a part of it. Others
/// that programs are writing stay, as on a [mount](SpaceVfs::drop_unfinished_packs).
pub fn drop_unfinished_packs(disk: &Disk, begin: &[u8]) -> Result<()> {
    let dir = format!("{GIT_DIR}/objects/pack");
    let names = disk.names(&dir).map_err(|err| at("list", &dir, &err))?;
    for name in names.iter().filter(|name| name.starts_with(TMP_PACK)) {
        let path = format!("{dir}/{name}");
        let read = disk.open_file(&path).and_then(|file| {
            let mut found = Vec::new();
            file.take(begin.len() as u64).read_to_end(&mut found)?;
            Ok(found)
        });
        let found = match read {
            Err(err) if is_replaced(&err) => continue,
            read => read.map_err(|err| at("read", &path, &err))?,
        };
        if found.len() < PACK_BEGIN_BYTES_MIN || !begin.starts_with(&found) {
            continue;
        }
        match disk.delete_file(&path) {
            Err(err) if !is_replaced(&err) => return Err(at("delete", &path, &err)),
            _ => {}
        }
    }
    Ok(())
}
