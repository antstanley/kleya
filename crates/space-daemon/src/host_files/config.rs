//! The settings with which uv keeps environments and its cache outside the mount.
//!
//! uv reads them as those of the system, below everything that a project or a user has set.

use super::{
    place::{at, own_dir},
    tree::{look, open_dir},
};
use nix::{
    errno::Errno,
    fcntl::{openat, renameat, OFlag},
    sys::stat::Mode,
    unistd::{unlinkat, UnlinkatFlags},
};
use space_nfs::{crash_point, full_disk_point};
use std::{
    ffi::CStr,
    fs::File,
    io::{self, Read as _, Write as _},
    path::Path,
};

const FILE: &CStr = c"uv.toml";
/// The same file while it is written. Only one thread of one daemon does that at a time.
const UNFINISHED: &CStr = c".uv.toml.new";

/// What the file says for the directory `path` of a workspace.
fn text_for(path: &Path) -> io::Result<String> {
    let cache = path.join("uv");
    let cache = cache.to_str();
    let cache = cache.ok_or_else(|| io::Error::other("the path of the directory is not UTF-8"))?;
    // A string of JSON is one of TOML too, except for this character.
    let cache = serde_json::to_string(cache)?.replace('\u{7f}', "\\u007f");
    Ok(format!(
        "# Written by kleya-spaced\n\
         preview-features = [\"centralized-project-envs\"]\n\
         cache-dir = {cache}\n"
    ))
}

/// Whether the file in `dir` has `text` already.
fn has(dir: &File, text: &str) -> bool {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let Ok(file) = openat(dir, FILE, flags, Mode::empty()) else {
        return false;
    };
    let mut found = Vec::new();
    let file = File::from(file).take(text.len() as u64 + 1);
    { file }.read_to_end(&mut found).is_ok() && found == text.as_bytes()
}

/// Write `config/uv/uv.toml` below `dir`, which is the directory `path` of a workspace, unless it
/// is there. So it also stays usable on a full disk. Says whether there was no such file before.
pub(super) fn write(dir: &File, path: &Path) -> io::Result<bool> {
    let text = text_for(path)?;
    let mut config = open_dir(dir, c".")?;
    let mut place = path.to_path_buf();
    for (name, shown) in [(c"config", "config"), (c"uv", "uv")] {
        place.push(shown);
        let made = own_dir(&config, name, &place, true)?;
        let (below, _) = made
            .ok_or(io::ErrorKind::NotFound)
            .map_err(io::Error::from)?;
        config = below;
    }
    if has(&config, &text) {
        return Ok(false);
    }
    let is_first = look(&config, FILE)?.is_none();
    let written = replace(&config, &text);
    written.map_err(at(&place.join("uv.toml")))?;
    assert!(look(&config, UNFINISHED)?.is_none(), "it has its name");
    Ok(is_first)
}

fn replace(dir: &File, text: &str) -> io::Result<()> {
    full_disk_point()?;
    // A daemon that was killed can have left one.
    match unlinkat(dir, UNFINISHED, UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(errno) => return Err(errno.into()),
    }
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
    let mode = Mode::S_IRUSR | Mode::S_IWUSR;
    let file = openat(dir, UNFINISHED, flags, mode).map_err(io::Error::from)?;
    crash_point();
    File::from(file).write_all(text.as_bytes())?;
    renameat(dir, UNFINISHED, dir, FILE).map_err(io::Error::from)?;
    crash_point();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, MetadataExt as _},
    };

    fn written(path: &Path) -> io::Result<String> {
        let is_there = path.join("config/uv/uv.toml").symlink_metadata().is_ok();
        assert_ne!(write(&File::open(path).unwrap(), path)?, is_there);
        fs::read_to_string(path.join("config/uv/uv.toml"))
    }

    #[test]
    fn the_file_names_the_feature_and_the_cache_and_is_written_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let text = written(&path).unwrap();
        let cache = path.join("uv");
        assert!(text.contains("\npreview-features = [\"centralized-project-envs\"]\n"));
        assert!(text.ends_with(&format!("\ncache-dir = \"{}\"\n", cache.display())));
        let file = path.join("config/uv/uv.toml");
        let before = fs::metadata(&file).unwrap();
        assert_eq!(before.mode() & 0o777, 0o600);
        written(&path).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().ino(), before.ino());

        // What somebody has changed, or a crash has left, does not stay.
        fs::write(&file, format!("{text}offline = true\n")).unwrap();
        fs::write(path.join("config/uv/.uv.toml.new"), "x").unwrap();
        assert_eq!(written(&path).unwrap(), text);
    }

    #[test]
    fn a_link_is_replaced_and_what_it_leads_to_is_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        let outside = path.join("outside");
        fs::write(&outside, "mine").unwrap();
        fs::create_dir_all(path.join("config/uv")).unwrap();
        for name in ["uv.toml", ".uv.toml.new"] {
            symlink(&outside, path.join("config/uv").join(name)).unwrap();
        }
        assert!(written(&path).unwrap().contains("cache-dir"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "mine");

        fs::remove_dir_all(path.join("config")).unwrap();
        symlink(&path, path.join("config")).unwrap();
        let refused = written(&path).unwrap_err().to_string();
        assert!(refused.contains("config' is a link"), "{refused}");
    }

    #[test]
    fn a_path_with_special_characters_stays_one_string() {
        let text = text_for(Path::new("/a \"b\"\\\n\u{7f}\u{e9}")).unwrap();
        let cache = r#"cache-dir = "/a \"b\"\\\n\u007f"#.to_owned() + "\u{e9}/uv\"\n";
        assert!(text.ends_with(&cache), "{text}");
    }
}
