// SPDX-License-Identifier: GPL-3.0-or-later
//
// KNewStuff registry format based on KDE Discover (https://invent.kde.org/plasma/discover) -
// GPL-2.0-only OR GPL-3.0-only OR LicenseRef-KDE-Accepted-GPL

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use crate::types::ComponentType;

/// Whether `name` is a package's metadata file name.
pub(super) fn is_metadata_name(name: &OsStr) -> bool {
    name == "metadata.json" || name == "metadata.desktop"
}

/// The component name a resolved component path carries: its last component.
pub(super) fn extract_directory_name(path: &Path) -> Option<String> {
    path.file_name().and_then(OsStr::to_str).map(str::to_string)
}

/// Where one type's components sit for one run: the type's install folders,
/// the run's roots and the data directories among them, every path
/// normalized.
///
/// KNewStuff installs every component as one file or one folder straight
/// inside its type's install folder (each `installedfile` it records is a
/// direct child of the folder its `.knsrc` names, or of the KPackage root),
/// and the updater replaces a component where it found it. So a path is one
/// component only when it is a direct child of one of the type's own install
/// folders, and holds no run root: anything else (a root, a type's install
/// folder, a folder above one, another type's folder, a path deeper in a
/// package) is no component, whatever spelling names it.
#[derive(Clone, Debug, Default)]
pub(super) struct InstallDirs {
    folders: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    /// The roots the run installs into, and the home directory's legacy
    /// `.icons`: every type's install folder sits in one of them.
    data: Vec<PathBuf>,
    /// Every type's install folders below the run's data roots, and each
    /// type's canonical system folder below one: the folders that hold
    /// components, whichever type's registry an entry names.
    every_folder: Vec<PathBuf>,
}

impl InstallDirs {
    /// A user run's: the type's install folders under the user's data
    /// directory, the home directory's legacy `.icons` for icon and cursor
    /// themes, judged against the host's home, config and data directories.
    pub(super) fn user(component_type: ComponentType, roots: &[PathBuf]) -> Self {
        Self::user_between(
            component_type,
            roots,
            crate::paths::user_home(),
            &crate::paths::config_home(),
            &crate::paths::data_home(),
        )
    }

    /// [`Self::user`] with the run's home, config and data directories given,
    /// so a test builds every value it compares against from the values it
    /// sets rather than from the host's `HOME`/`XDG_*`. The home and config
    /// directories are roots a run may meet a component under, not data
    /// directories a type installs into, unless one is the data directory;
    /// any other root is a data directory.
    pub(super) fn user_between(
        component_type: ComponentType,
        roots: &[PathBuf],
        home: &Path,
        config: &Path,
        data_home: &Path,
    ) -> Self {
        let home = normalize_path(home);
        let config = normalize_path(config);
        let data_home = normalize_path(data_home);
        let roots = normalized(roots);
        let mut dirs = Self {
            folders: Vec::new(),
            roots: roots.clone(),
            data: Vec::new(),
            every_folder: Vec::new(),
        };
        for root in &roots {
            if (*root != home && *root != config) || *root == data_home {
                dirs.add_data_root(component_type, root);
            }
        }
        if roots.contains(&home) {
            let icons = home.join(".icons");
            if matches!(
                component_type,
                ComponentType::IconTheme | ComponentType::CursorTheme
            ) {
                dirs.add(icons.clone());
            }
            dirs.data.push(icons);
        }
        dirs
    }

    /// A `--system` run's: the type's install folders under each system data
    /// root, whatever the user's `HOME` or `XDG_*` equal, and the type's
    /// canonical system folder, which `--system` discovery scans.
    pub(super) fn system(component_type: ComponentType, roots: &[PathBuf]) -> Self {
        let roots = normalized(roots);
        let mut dirs = Self {
            folders: Vec::new(),
            roots: roots.clone(),
            data: Vec::new(),
            every_folder: Vec::new(),
        };
        for root in &roots {
            dirs.add_data_root(component_type, root);
        }
        dirs.add(normalize_path(&component_type.system_path()));
        dirs
    }

    /// Adds the data directory `root` and, for every type, its install folders
    /// below it: its user folder and its system folder's place below
    /// `/usr/share`, which differ only for cursor themes (`icons`) and SDDM
    /// themes. This type's go to `folders`, every type's to `every_folder`; a
    /// type's canonical system folder below the root joins `every_folder` too,
    /// since a run that meets it treats it as an install folder, and joins
    /// `folders` for the type itself, so a direct child of it is one of that
    /// type's components.
    fn add_data_root(&mut self, component_type: ComponentType, root: &Path) {
        self.data.push(root.to_path_buf());
        for &other in ComponentType::all() {
            let system = other.system_path();
            for relative in [
                other.user_suffix().map(Path::new),
                system.strip_prefix("/usr/share").ok(),
            ]
            .into_iter()
            .flatten()
            {
                let folder = normalize_path(&root.join(relative));
                push_unique(&mut self.every_folder, folder.clone());
                if other == component_type {
                    push_unique(&mut self.folders, folder);
                }
            }
            let canonical = normalize_path(&system);
            if canonical.starts_with(root) {
                push_unique(&mut self.every_folder, canonical.clone());
                if other == component_type {
                    push_unique(&mut self.folders, canonical);
                }
            }
        }
    }

    fn add(&mut self, folder: PathBuf) {
        push_unique(&mut self.folders, folder);
    }

    /// The run's roots, normalized.
    pub(super) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Whether `path` is a run root, a data directory, an install folder of
    /// any type or a folder above one: a folder that holds components and is
    /// never one.
    pub(super) fn is_top_level(&self, path: &Path) -> bool {
        let path = normalize_path(path);
        self.roots
            .iter()
            .chain(&self.data)
            .chain(&self.folders)
            .chain(&self.every_folder)
            .any(|dir| dir.starts_with(&path))
    }

    /// Whether `path` lies in one of the run's data directories.
    pub(super) fn in_data(&self, path: &Path) -> bool {
        let path = normalize_path(path);
        self.data.iter().any(|dir| path.starts_with(dir))
    }

    /// Whether `path` is one component: a direct child of one of the type's
    /// install folders that is no run root, data directory or install folder
    /// of any type, and holds none.
    pub(super) fn holds(&self, path: &Path) -> bool {
        let path = normalize_path(path);
        path.parent()
            .is_some_and(|parent| self.folders.iter().any(|folder| folder == parent))
            && !self.is_top_level(&path)
    }

    /// Resolves the path a registry entry's `installedfile` names to the
    /// component's own path.
    ///
    /// A trailing `metadata.json` or `metadata.desktop` is a package folder's
    /// metadata only where dropping it leaves a component: the path itself
    /// when it is one (a file of either name straight in its type's install
    /// folder), else the nearest folder above it that is one, reached through
    /// metadata segments alone (`<dir>/metadata.json/metadata.json`, an
    /// earlier release's spelling). Any other path is returned as it is, and
    /// names no component.
    pub(super) fn resolve(&self, path: &Path) -> PathBuf {
        let mut candidate = path;
        loop {
            if self.holds(candidate) {
                return candidate.to_path_buf();
            }
            match candidate.parent() {
                Some(parent) if candidate.file_name().is_some_and(is_metadata_name) => {
                    candidate = parent;
                }
                _ => return path.to_path_buf(),
            }
        }
    }

    /// The install a registry entry's `installedfile` names, component or
    /// not: what [`Self::resolve`] gives when that is a component, else the
    /// folder the path's trailing `metadata.*` segments sit in, the install an
    /// entry recorded under another data directory's spelling names.
    pub(super) fn named_install(&self, installed: &Path) -> PathBuf {
        let resolved = self.resolve(installed);
        if self.holds(&resolved) {
            return resolved;
        }
        let mut named = installed;
        while named.file_name().is_some_and(is_metadata_name)
            && let Some(parent) = named.parent()
        {
            named = parent;
        }
        named.to_path_buf()
    }
}

/// Adds `folder` to `folders` unless it is there.
fn push_unique(folders: &mut Vec<PathBuf>, folder: PathBuf) {
    if !folders.contains(&folder) {
        folders.push(folder);
    }
}

fn normalized(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots.iter().map(|root| normalize_path(root)).collect()
}

/// Determines the correct registry path for the installedfile element.
///
/// A cursor theme records `<dir>/*`: its installed files are the cursors, and
/// the theme carries no `metadata.json`. A directory wallpaper records
/// `<dir>/*` too, the spelling KNewStuff writes for one, and a directory of
/// any other type records its `metadata.json`. A file records itself, and so
/// does a directory named like a metadata file, so no line this writes for a
/// type other than a cursor theme holds a metadata name above its last
/// segment, the nested spelling an earlier release left.
pub(super) fn registry_installed_file_path(
    installed_path: &Path,
    component_type: ComponentType,
) -> String {
    if component_type == ComponentType::CursorTheme {
        return format!("{}/*", installed_path.to_string_lossy());
    }
    if installed_path.is_file() || installed_path.file_name().is_some_and(is_metadata_name) {
        return installed_path.to_string_lossy().to_string();
    }
    if component_type == ComponentType::Wallpaper {
        return format!("{}/*", installed_path.to_string_lossy());
    }
    format!("{}/metadata.json", installed_path.to_string_lossy())
}

/// Extracts date part from ISO timestamp.
pub(crate) fn extract_date_from_iso(iso: &str) -> String {
    iso.split('T').next().unwrap_or(iso).to_string()
}

/// Normalizes an absolute `path` lexically: folds `.` and `..` without
/// touching the filesystem, so two spellings of one directory (`/a/b/../c`
/// and `/a/c`) compare equal without following a symlink. A `..` cannot climb
/// above the filesystem root. The registry id cache keys and the discovered
/// component paths are normalized with this, never with `canonicalize`, whose
/// symlink resolution would let a `--system` trust check compare a resolved
/// path against the original spelling.
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                out.push(component.as_os_str());
            }
            std::path::Component::Normal(_) => out.push(component.as_os_str()),
        }
    }
    out
}

/// The install root an `installedfile` element names, in the spelling the id
/// cache keys an install by: a trailing `/*` dropped, resolved as
/// [`InstallDirs::resolve`] resolves it, and `.`/`..` folded lexically.
pub(super) fn normalize_installed_path(
    installed_file: &str,
    install_dirs: &InstallDirs,
) -> PathBuf {
    let path = Path::new(installed_file.strip_suffix("/*").unwrap_or(installed_file));
    normalize_path(&install_dirs.resolve(path))
}

/// The name a registry entry's `installedfile` answers to in a lookup by
/// name: the component's name when it resolves to one, else the name of the
/// folder its trailing `metadata.*` segments sit in, the reading a lookup of a
/// component discovery found by scanning keeps for an entry recorded under
/// another data directory's spelling.
pub(super) fn lookup_name(installed: &Path, install_dirs: &InstallDirs) -> Option<String> {
    extract_directory_name(&install_dirs.named_install(installed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    fn user(
        component_type: ComponentType,
        roots: &[&str],
        home: &str,
        config: &str,
    ) -> InstallDirs {
        InstallDirs::user_between(
            component_type,
            &paths(roots),
            Path::new(home),
            Path::new(config),
            Path::new("/d"),
        )
    }

    fn wallpaper_dirs() -> InstallDirs {
        user(ComponentType::Wallpaper, &["/d"], "/h", "/c")
    }

    fn resolved(path: &str) -> PathBuf {
        wallpaper_dirs().resolve(Path::new(path))
    }

    #[test]
    fn a_user_run_installs_into_each_data_root_and_the_home_icons() {
        let dirs = wallpaper_dirs();
        assert_eq!(dirs.folders, paths(&["/d/wallpapers"]));
        assert_eq!(dirs.roots, paths(&["/d"]));
        let dirs = user(ComponentType::CursorTheme, &["/h", "/d/./x/.."], "/h", "/c");
        assert_eq!(
            dirs.folders,
            paths(&["/d/icons", "/h/.icons"]),
            "the home directory holds only its legacy .icons"
        );
        assert_eq!(dirs.roots, paths(&["/h", "/d"]));
        assert_eq!(
            user(ComponentType::SddmTheme, &["/s"], "/h", "/c").folders,
            paths(&["/s/sddm/themes"])
        );
        assert_eq!(
            user(ComponentType::CursorTheme, &["/h"], "/h", "/c").folders,
            paths(&["/h/.icons"])
        );
    }

    /// A `--system` run's install folders come from its roots alone: a root
    /// equal to the user's home or config directory (`HOME=/usr/local/share`)
    /// is a data directory like any other, so a lone `metadata.json` straight
    /// in its wallpapers folder is that file, never the folder.
    #[test]
    fn a_system_run_installs_into_each_root_whatever_the_home_directory_is() {
        let dirs = InstallDirs::system(ComponentType::Wallpaper, &paths(&["/usr/local/share"]));
        assert_eq!(
            dirs.folders,
            paths(&["/usr/local/share/wallpapers", "/usr/share/wallpapers"])
        );
        let leaf = Path::new("/usr/local/share/wallpapers/metadata.json");
        assert_eq!(dirs.resolve(leaf), leaf);
        assert!(dirs.holds(leaf));
        assert!(!dirs.holds(Path::new("/usr/local/share/wallpapers")));
        let dirs = InstallDirs::system(ComponentType::CursorTheme, &paths(&["/usr/local/share"]));
        assert_eq!(
            dirs.folders,
            paths(&["/usr/local/share/icons", "/usr/share/icons"])
        );
    }

    /// A `--system` root above `/usr/share` holds its own type folder and the
    /// canonical one: a lone `metadata.json` straight in it is the component
    /// itself, never the whole type folder.
    #[test]
    fn a_system_root_above_the_system_folder_holds_its_type_folder() {
        let dirs = InstallDirs::system(ComponentType::Wallpaper, &paths(&["/usr"]));
        assert_eq!(
            dirs.folders,
            paths(&["/usr/wallpapers", "/usr/share/wallpapers"])
        );
        let leaf = Path::new("/usr/share/wallpapers/metadata.json");
        assert_eq!(dirs.resolve(leaf), leaf);
        assert!(dirs.holds(leaf));
    }

    /// A user run's home or config directory at or above the type's system
    /// folder makes that folder no install folder of the user's: the leaf strip
    /// never climbs to it, and a lone `metadata.json` in it is no user
    /// component.
    #[test]
    fn a_home_or_config_root_above_the_system_folder_installs_nothing_there() {
        for (roots, home, config) in [
            (["/usr"], "/usr", "/c"),
            (["/usr"], "/h", "/usr"),
            (["/usr/share"], "/usr/share", "/c"),
        ] {
            let dirs = user(ComponentType::Wallpaper, &roots, home, config);
            assert_eq!(
                dirs.folders,
                Vec::<PathBuf>::new(),
                "{roots:?} {home} {config}"
            );
            let leaf = Path::new("/usr/share/wallpapers/metadata.json");
            assert_eq!(dirs.resolve(leaf), leaf, "{roots:?} {home} {config}");
            assert!(!dirs.holds(leaf), "{roots:?} {home} {config}");
            assert!(
                !dirs.holds(Path::new("/usr/share/wallpapers")),
                "{roots:?} {home} {config}"
            );
        }
    }

    /// The home and config directories are roots a run may meet a component
    /// under, not data directories a type installs into: nothing below either
    /// is a component, and a metadata leaf in one never names the folder above
    /// it.
    #[test]
    fn the_home_and_config_directories_hold_no_type_install_dir() {
        let dirs = user(ComponentType::Wallpaper, &["/h", "/c", "/d"], "/h", "/c");
        assert_eq!(dirs.folders, paths(&["/d/wallpapers"]));
        for leaf in [
            "/h/wallpapers/metadata.json",
            "/c/wallpapers/metadata.json",
            "/h/metadata.json",
            "/c/metadata.json",
        ] {
            let leaf = Path::new(leaf);
            assert_eq!(dirs.resolve(leaf), leaf, "{leaf:?}");
            assert!(!dirs.holds(leaf), "{leaf:?}");
        }
    }

    /// A home or config directory that is also the run's data directory still
    /// holds the type's folder: the run installs there.
    #[test]
    fn a_home_or_config_directory_that_is_the_data_directory_holds_the_type_directory() {
        let dirs = InstallDirs::user_between(
            ComponentType::Wallpaper,
            &paths(&["/h"]),
            Path::new("/h"),
            Path::new("/c"),
            Path::new("/h"),
        );
        assert_eq!(
            dirs.folders,
            paths(&["/h/wallpapers"]),
            "the home directory is the data directory"
        );
        let dirs = InstallDirs::user_between(
            ComponentType::Wallpaper,
            &paths(&["/c"]),
            Path::new("/h"),
            Path::new("/c"),
            Path::new("/c"),
        );
        assert_eq!(
            dirs.folders,
            paths(&["/c/wallpapers"]),
            "the config directory is the data directory"
        );
    }

    /// A run root, or a folder holding one, is no component even where it is
    /// a direct child of an install folder: the leaf strip never climbs to it.
    #[test]
    fn a_root_inside_an_install_folder_is_no_component() {
        let dirs = InstallDirs::user_between(
            ComponentType::Wallpaper,
            &paths(&["/d", "/d/wallpapers/cfg", "/d/wallpapers/G/home"]),
            Path::new("/d/wallpapers/G/home"),
            Path::new("/d/wallpapers/cfg"),
            Path::new("/d"),
        );
        let leaf = Path::new("/d/wallpapers/cfg/metadata.json");
        assert_eq!(dirs.resolve(leaf), leaf);
        for path in [
            "/d/wallpapers/cfg",
            "/d/wallpapers/G",
            leaf.to_str().unwrap(),
        ] {
            assert!(!dirs.holds(Path::new(path)), "{path}");
        }
        assert!(dirs.holds(Path::new("/d/wallpapers/F")));
    }

    #[test]
    fn any_run_of_metadata_segments_over_a_package_folder_resolves_to_the_folder() {
        for path in [
            "/d/wallpapers/F",
            "/d/wallpapers/F/metadata.json",
            "/d/wallpapers/F/metadata.desktop",
            "/d/wallpapers/F/metadata.json/metadata.json/metadata.json/metadata.json/metadata.json",
            "/d/wallpapers/F/metadata.desktop/metadata.json/metadata.desktop",
        ] {
            assert_eq!(resolved(path), PathBuf::from("/d/wallpapers/F"), "{path}");
        }
        assert_eq!(
            resolved("/d/wallpapers/F/contents/metadata.json"),
            PathBuf::from("/d/wallpapers/F/contents/metadata.json"),
            "a folder below the package folder is no component"
        );
    }

    #[test]
    fn a_metadata_file_straight_in_an_install_dir_is_the_component() {
        for path in [
            "/d/wallpapers/metadata.json",
            "/d/wallpapers/metadata.desktop",
        ] {
            assert_eq!(resolved(path), PathBuf::from(path), "{path}");
        }
        assert_eq!(
            resolved("/d/wallpapers/metadata.json/metadata.json"),
            PathBuf::from("/d/wallpapers/metadata.json")
        );
        assert_eq!(
            resolved("/d/./wallpapers/x/../metadata.json"),
            PathBuf::from("/d/./wallpapers/x/../metadata.json"),
            "an install dir spelled with `.` and `..` is still one"
        );
    }

    #[test]
    fn a_metadata_leaf_never_resolves_to_a_root_or_above_an_install_dir() {
        for path in ["/d/metadata.json", "/metadata.json", "metadata.json"] {
            assert_eq!(resolved(path), PathBuf::from(path), "{path}");
        }
        let none = InstallDirs::default();
        for path in [
            "/metadata.json/metadata.json",
            "/e/F/metadata.json/metadata.json",
        ] {
            assert_eq!(
                none.resolve(Path::new(path)),
                PathBuf::from(path),
                "with no install folder known nothing is a component: {path}"
            );
        }
    }

    /// A lookup by name keys an entry by its component's name, and an entry
    /// naming no component of this run (recorded under another data
    /// directory) by the folder its metadata segments sit in.
    #[test]
    fn a_lookup_name_is_the_components_or_the_folder_above_its_metadata() {
        let dirs = user(ComponentType::PlasmaWidget, &["/d"], "/h", "/c");
        for (path, name) in [
            ("/d/plasma/plasmoids/org.a/metadata.json", "org.a"),
            ("/d/plasma/plasmoids/org.a", "org.a"),
            (
                "/old/share/plasma/plasmoids/org.b/metadata.desktop",
                "org.b",
            ),
            ("/old/org.c/metadata.json/metadata.json", "org.c"),
        ] {
            assert_eq!(
                lookup_name(Path::new(path), &dirs).as_deref(),
                Some(name),
                "{path}"
            );
        }
        assert_eq!(
            lookup_name(Path::new("/d/wallpapers/metadata.json"), &wallpaper_dirs()).as_deref(),
            Some("metadata.json"),
            "a file straight in its type folder keeps its own name"
        );
    }

    /// A directory wallpaper records KNewStuff's own `<dir>/*`, as a cursor
    /// theme does. A directory of any other type records its `metadata.json`;
    /// a file, or a directory named like a metadata file, records itself.
    #[test]
    fn a_directory_wallpaper_records_knewstuffs_wildcard() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("F");
        let named = dir.path().join("metadata.json");
        let file = dir.path().join("Nature.png");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(&file, b"png").unwrap();

        assert_eq!(
            registry_installed_file_path(&package, ComponentType::Wallpaper),
            format!("{}/*", package.display())
        );
        assert_eq!(
            registry_installed_file_path(&package, ComponentType::PlasmaWidget),
            format!("{}/metadata.json", package.display())
        );
        assert_eq!(
            registry_installed_file_path(&named, ComponentType::Wallpaper),
            named.display().to_string()
        );
        assert_eq!(
            registry_installed_file_path(&file, ComponentType::Wallpaper),
            file.display().to_string()
        );
        assert_eq!(
            registry_installed_file_path(&package, ComponentType::CursorTheme),
            format!("{}/*", package.display())
        );
    }
}
