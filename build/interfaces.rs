//! The interface packages selected for `ros_env`, as codegen needs them.

use std::path::PathBuf;

/// A single generated interface package ready for codegen.
pub(crate) struct SelectedInterface {
    /// The package name, which is also the name of its module in `ros_env`.
    pub(crate) name: String,
    /// The installed crate, `<prefix>/share/<package>/rust`.
    pub(crate) rust_dir: PathBuf,
    /// Interface packages this one refers to through `use crate::<dependency>`.
    pub(crate) dependencies: Vec<String>,
}

/// The generated interface packages exposed by `ros_env`, sorted by name.
pub(crate) struct InterfaceSelection {
    /// The selected packages, sorted by name.
    packages: Vec<SelectedInterface>,
}

impl InterfaceSelection {
    /// Create a selection of `packages`, sorted by name so the generated file does not
    /// depend on the order they were found in.
    pub(crate) fn new(mut packages: Vec<SelectedInterface>) -> Self {
        packages.sort_by(|a, b| a.name.cmp(&b.name));
        Self { packages }
    }

    /// Return the selected packages, sorted by name.
    pub(crate) fn packages(&self) -> &[SelectedInterface] {
        &self.packages
    }
}
