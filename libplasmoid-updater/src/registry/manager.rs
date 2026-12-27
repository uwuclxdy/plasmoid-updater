// SPDX-License-Identifier: GPL-3.0-or-later
//
// KNewStuff registry format based on KDE Discover (https://invent.kde.org/plasma/discover) -
// GPL-2.0-only OR GPL-3.0-only OR LicenseRef-KDE-Accepted-GPL

use std::path::PathBuf;

use crate::{Result, types::ComponentType};

use super::{read_registry_file, registry_path};

/// Entry from a KNewStuff registry file.
#[derive(Debug, Clone)]
pub(crate) struct RegistryEntry {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) installed_path: PathBuf,
    pub(crate) release_date: String,
}

/// Manages KNewStuff registry files for a specific component type.
///
/// Provides a higher-level API for reading, finding, and updating
/// registry entries within a single `.knsregistry` file.
pub(crate) struct RegistryManager {
    file_path: PathBuf,
}

impl RegistryManager {
    /// Creates a `RegistryManager` for the given component type.
    /// Returns `None` if the component type has no associated registry file.
    pub(crate) fn for_component_type(component_type: ComponentType) -> Option<Self> {
        registry_path(component_type).map(|file_path| Self { file_path })
    }

    /// A manager reading a registry path a test gives, so a test builds the
    /// path from the values it sets.
    #[cfg(test)]
    pub(super) fn at(file_path: PathBuf) -> Self {
        Self { file_path }
    }

    /// Reads all entries from the registry file.
    ///
    /// A registry path [`crate::paths::absence`] proves absent (missing, under
    /// a regular file, or too long to name) reads as empty; any other failure
    /// to inspect it (a permission error) is an error, never an empty registry.
    pub(crate) fn read_entries(&self) -> Result<Vec<RegistryEntry>> {
        match self.file_path.try_exists() {
            Ok(false) => return Ok(Vec::new()),
            Ok(true) => {}
            Err(e) if crate::paths::absence(&e).is_some() => return Ok(Vec::new()),
            Err(e) => {
                return Err(crate::Error::Io {
                    path: self.file_path.clone(),
                    source: e,
                });
            }
        }
        match read_registry_file(&self.file_path) {
            Err(crate::Error::Io { source, .. }) if crate::paths::absence(&source).is_some() => {
                Ok(Vec::new())
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parse_error_names_the_registry_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("colorschemes.knsregistry");
        std::fs::write(&path, "<hotnewstuffregistry><stuff category=\"112\">").unwrap();
        let manager = RegistryManager {
            file_path: path.clone(),
        };

        let err = manager.read_entries().unwrap_err();

        assert!(matches!(&err, crate::Error::Parse { .. }), "{err}");
        let prefix = format!("failed to parse knewstuff registry: {}: ", path.display());
        assert!(err.to_string().starts_with(&prefix), "{err}");
    }

    #[test]
    fn a_registry_path_that_cannot_be_looked_at_is_an_error_not_an_empty_registry() {
        use std::os::unix::fs::PermissionsExt as _;

        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let closed = dir.path().join("closed");
        std::fs::create_dir_all(&closed).unwrap();
        let path = closed.join("colorschemes.knsregistry");
        let manager = RegistryManager {
            file_path: path.clone(),
        };
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = manager.read_entries();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.unwrap_err();
        assert!(
            matches!(&err, crate::Error::Io { path: reported, .. } if *reported == path),
            "{err}"
        );
    }
}
