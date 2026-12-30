//! Finds out where a place of a harness really is, by the variables and links of the operator.

use crate::places::{places_of, Places};
use kleya_core::Result;
use node_core::library::{harness::moving_variable, HarnessId, LibraryCause};
use rustix::fs::{access, Access};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{OsStr, OsString},
    fs,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
};

/// Links on one way, as in the kernel of Linux.
const LINKS_MAX: usize = 40;

/// What the machine of the operator says about the directories of its harnesses.
pub struct Surroundings<'a> {
    /// The environment of `kleya`.
    pub variables: &'a BTreeMap<String, OsString>,
    /// Whether a path is in a mounted Space. Nothing looks at such a path, because a Space whose
    /// daemon is gone never answers.
    pub is_in_space: &'a dyn Fn(&Path) -> bool,
    /// Directories in which a harness looks for programs, as in `PATH`.
    pub search_path: &'a str,
}

/// A link of the operator on the way to a place.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Link {
    /// Where the link is.
    pub at: PathBuf,
    /// Where the way leads in the end.
    pub to: PathBuf,
    /// Whether Kleya can write there, so that consent is all that is missing.
    pub is_usable: bool,
}

/// Where a place is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its path as the record has it.
    pub real: String,
    /// The first link on the way that belongs to the operator.
    pub link: Option<Link>,
    /// The variable that moves it.
    pub variable: Option<&'static str>,
}

/// Every place of some harnesses.
#[derive(Debug, Default)]
pub struct Resolved {
    pub places: BTreeMap<&'static str, Found>,
    /// Places and variables that cannot be used, and links that lead to them.
    pub conflicts: Vec<(String, LibraryCause)>,
    pub blocked_links: Vec<Link>,
}

impl Resolved {
    pub fn to_places(&self) -> Places {
        let places = self.places.iter();
        let places = places.map(|(place, found)| ((*place).to_owned(), found.real.clone()));
        Places::new(places.collect())
    }
}

/// The home directory under both of its names.
pub struct HomeDirectory<'a> {
    /// As `HOME` has it.
    pub given: &'a Path,
    /// Without links.
    pub real: &'a Path,
}

/// Find every place of `harnesses`.
pub fn resolve(
    home: &HomeDirectory<'_>,
    harnesses: &[HarnessId],
    around: &Surroundings<'_>,
) -> Result<Resolved> {
    let mut resolved = Resolved::default();
    let value = |name: &str| around.variables.get(name).filter(|value| !value.is_empty());
    let variables = harnesses
        .iter()
        .flat_map(|harness| harness.directory_variables());
    for name in variables {
        let is_followed = harnesses
            .iter()
            .flat_map(|harness| places_of(&[*harness]))
            .any(|place| moving_variable(place).is_some_and(|(known, _)| known == *name));
        let is_usable = |value: &OsString| is_followed && Path::new(value).is_absolute();
        if value(name).is_some_and(|value| !is_usable(value)) {
            resolved
                .conflicts
                .push(((*name).to_owned(), LibraryCause::Machine));
        }
    }
    for place in places_of(harnesses) {
        let mover = moving_variable(place).and_then(|(name, directory)| {
            let value = value(name).filter(|value| Path::new(value).is_absolute())?;
            Some((name, value, &place[directory.len()..]))
        });
        let (path, variable) = match mover {
            Some((name, value, rest)) => {
                let path = Path::new(value).join(rest.trim_start_matches('/'));
                (path, Some(name))
            }
            None => (home.given.join(place), None),
        };
        match walk(home, &path, around.is_in_space) {
            Ok((real, link)) if is_usable(home, &real, link.is_some() || variable.is_some())? => {
                let link = link.map(|at| Link {
                    at,
                    to: real.clone(),
                    is_usable: true,
                });
                match key_of(home.real, &real) {
                    Some(real) => {
                        resolved.places.insert(
                            place,
                            Found {
                                real,
                                link,
                                variable,
                            },
                        );
                    }
                    None => resolved
                        .conflicts
                        .push((place.to_owned(), LibraryCause::Path)),
                }
            }
            Ok((real, link)) => {
                resolved
                    .conflicts
                    .push((place.to_owned(), LibraryCause::Path));
                resolved.blocked_links.extend(link.map(|at| Link {
                    at,
                    to: real,
                    is_usable: false,
                }));
            }
            Err(Refused) => resolved
                .conflicts
                .push((place.to_owned(), LibraryCause::Path)),
        }
    }
    Ok(resolved)
}

/// The path of the record: below the home directory, or absolute. None if it is not UTF-8.
fn key_of(home: &Path, real: &Path) -> Option<String> {
    let below = real.strip_prefix(home).unwrap_or(real);
    below
        .to_str()
        .filter(|key| !key.is_empty() && *key != "/")
        .map(str::to_owned)
}

/// The path that a record means.
pub fn path_of(home: &Path, key: &str) -> PathBuf {
    // An absolute one replaces the home directory.
    home.join(key)
}

/// Where the path of a record leads now, if that is elsewhere.
pub fn leads_elsewhere(
    home: &HomeDirectory<'_>,
    key: &str,
    is_in_space: &dyn Fn(&Path) -> bool,
) -> Option<String> {
    let (real, _) = walk(home, &path_of(home.real, key), is_in_space).ok()?;
    key_of(home.real, &real).filter(|now| now != key)
}

/// Whether the way to `path` leads around every Space.
pub fn is_reachable(
    home: &HomeDirectory<'_>,
    path: &Path,
    is_in_space: &dyn Fn(&Path) -> bool,
) -> bool {
    walk(home, path, is_in_space).is_ok()
}

/// Whether Kleya may write at a place that a link or variable has named: its directory belongs to
/// the operator and can be written.
fn is_usable(home: &HomeDirectory<'_>, real: &Path, is_led: bool) -> Result<bool> {
    if !is_led {
        return Ok(true);
    }
    debug_assert!(home.real.is_absolute() && real.is_absolute());
    let directory = real.ancestors().find(|path| path.is_dir());
    let Some(directory) = directory else {
        return Ok(false);
    };
    let is_own = fs::metadata(directory)?.uid() == rustix::process::geteuid().as_raw();
    Ok(is_own && access(directory, Access::WRITE_OK | Access::EXEC_OK).is_ok())
}

/// The way leads into a Space, in a circle, or through something that cannot be looked at.
struct Refused;

type Walked = std::result::Result<(PathBuf, Option<PathBuf>), Refused>;

/// Follow every link on the way to `path`, of which only the end may not exist. Returns the path
/// without links, and the first link of the operator. A link of `root` outside of the home
/// directory, such as `/tmp` on macOS, belongs to the system.
fn walk(home: &HomeDirectory<'_>, path: &Path, is_in_space: &dyn Fn(&Path) -> bool) -> Walked {
    assert!(path.is_absolute(), "variables and homes are");
    let (mut at, rest) = match path.strip_prefix(home.given) {
        Ok(below) => (home.real.to_path_buf(), below),
        Err(_) => (PathBuf::from("/"), path),
    };
    let mut left: VecDeque<OsString> = parts(rest).map(OsStr::to_owned).collect();
    let (mut first, mut count) = (None, 0);
    while let Some(part) = left.pop_front() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        if is_in_space(&next) {
            return Err(Refused);
        }
        let found = match fs::symlink_metadata(&next) {
            Ok(found) => found,
            Err(error) if is_absent(&error) => {
                at = next;
                continue;
            }
            Err(_) => return Err(Refused),
        };
        if !found.is_symlink() {
            at = next;
            continue;
        }
        count += 1;
        if count > LINKS_MAX {
            return Err(Refused);
        }
        if found.uid() != 0 || next.starts_with(home.real) {
            first.get_or_insert(next.clone());
        }
        let target = fs::read_link(&next).map_err(|_| Refused)?;
        if target.is_absolute() {
            at = PathBuf::from("/");
        }
        for part in parts(&target).collect::<Vec<_>>().into_iter().rev() {
            left.push_front(part.to_owned());
        }
    }
    Ok((at, first))
}

fn is_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn parts(path: &Path) -> impl Iterator<Item = &OsStr> {
    path.components().filter_map(|part| match part {
        Component::Normal(name) => Some(name),
        Component::ParentDir => Some(OsStr::new("..")),
        Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    #[test]
    fn a_record_has_paths_below_the_home_directory_or_absolute_ones() {
        let key = |path: &str| key_of(Path::new("/home/a"), Path::new(path));
        assert_eq!(key("/home/a/.codex"), Some(".codex".into()));
        assert_eq!(key("/home/ab"), Some("/home/ab".into()));
        // Neither the home directory itself nor the root of the system.
        assert_eq!((key("/home/a"), key("/")), (None, None));
    }

    #[test]
    fn a_way_ends_at_too_many_links_and_where_nobody_can_look() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let home = HomeDirectory {
            given: &root.join("home"),
            real: &root.join("home"),
        };
        let walk = |path: &Path| walk(&home, path, &|_| false);
        symlink("end", root.join("0")).unwrap();
        for at in 1..=LINKS_MAX {
            symlink((at - 1).to_string(), root.join(at.to_string())).unwrap();
        }
        for (count, is_followed) in [
            (LINKS_MAX - 1, true),
            (LINKS_MAX, true),
            (LINKS_MAX + 1, false),
        ] {
            // The first one has the number zero.
            let path = root.join((count - 1).to_string());
            let expected = is_followed.then(|| (root.join("end"), Some(path.clone())));
            assert_eq!(walk(&path).ok(), expected, "{count}");
        }
        if !rustix::process::geteuid().is_root() {
            let closed = root.join("closed");
            fs::create_dir(&closed).unwrap();
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(walk(&closed.join("a")).is_err());
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(walk(&closed.join("a")).is_ok());
            // A link of the system needs no consent. macOS and most systems with Linux have one.
            let is_link = |path: &&str| fs::symlink_metadata(path).is_ok_and(|f| f.is_symlink());
            for link in ["/bin", "/tmp", "/var"].into_iter().filter(is_link) {
                assert_eq!(walk(Path::new(link)).ok().unwrap().1, None, "{link}");
            }
        }
    }
}
