//! Finds the generated interface crates installed on `AMENT_PREFIX_PATH` and selects
//! the ones `ros_env` exposes.
//!
//! The types follow a package from discovery to codegen:
//!
//! - [`InterfaceRegistry`] indexes the crates on `AMENT_PREFIX_PATH` by package name, each
//!   an [`InstalledCrate`] from the first prefix that provides it, which knows where its
//!   files are.
//! - [`ParsedGeneratedCrate`] is what an installed crate reads from its manifest, its
//!   `include` marker and dependencies, parsed only once the crate is considered.
//! - [`InterfaceSelection`] is the result, a [`SelectedInterface`] for each package
//!   `ros_env` exposes, combining the location and the dependencies for codegen.

use super::cargo::rerun_if_path_changed;
use ament_rs::search_paths::get_search_paths;
use cargo_toml::Manifest;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

/// The table under `[package.metadata]` where generated crates carry the `include`
/// marker.
pub(crate) const METADATA_TABLE: &str = "ros-env";

/// Installed crates under `<prefix>/share/<package>/rust/Cargo.toml` after resolving
/// overlay precedence. Each manifest is parsed at most once, when it is first needed.
pub(crate) struct InterfaceRegistry {
    /// The crates by package name, each from the first prefix that provides it.
    crates: BTreeMap<String, InstalledCrate>,
}

impl InterfaceRegistry {
    /// Discover installed Rust crates on `AMENT_PREFIX_PATH`.
    ///
    /// Returns `None` when `AMENT_PREFIX_PATH` is unset. Overlays precede underlays,
    /// so the first prefix providing a package wins.
    pub(crate) fn discover() -> Option<Self> {
        let prefixes: Vec<PathBuf> = get_search_paths()
            .ok()?
            .into_iter()
            .map(PathBuf::from)
            .collect();

        Some(Self::discover_from_prefixes(&prefixes))
    }

    /// Index the crates installed under `prefixes`, which are in `AMENT_PREFIX_PATH` order.
    /// `discover` passes the prefixes from the environment, and tests pass their own.
    pub(crate) fn discover_from_prefixes(prefixes: &[PathBuf]) -> Self {
        let mut crates = BTreeMap::new();

        for prefix in prefixes {
            for cargo_toml in Self::installed_manifests(prefix) {
                let Some(rust_dir) = cargo_toml.parent().map(Path::to_path_buf) else {
                    continue;
                };

                let installed = InstalledCrate {
                    rust_dir,
                    cargo_toml,
                    parsed: OnceCell::new(),
                };

                // Overlays come first, so the first prefix providing a package wins.
                crates
                    .entry(installed.package_name().to_owned())
                    .or_insert(installed);
            }
        }

        Self { crates }
    }

    /// Return what `ros-env` reads from the manifest of the installed crate `name`, failing
    /// with the manifest's path if it cannot be parsed.
    fn parsed_crate(&self, name: &str) -> Result<&ParsedGeneratedCrate, String> {
        self.crates
            .get(name)
            .ok_or_else(|| format!("internal error: `{name}` not in registry"))?
            .parsed()
    }

    /// Return the parsed manifest of `name`, a package of an `included` set, which only
    /// holds packages whose manifests parsed.
    fn included_crate(&self, name: &str) -> &ParsedGeneratedCrate {
        self.parsed_crate(name)
            .expect("included packages have parsed manifests")
    }

    /// Select every installed generated package that can be included.
    ///
    /// Starts from crates marked `[package.metadata.ros-env] include = true`, expands
    /// their `*` dependencies, and drops any package whose manifest cannot be parsed,
    /// whose name is invalid or whose transitive dependencies are incomplete. Returns the
    /// selection and one reason per dropped package.
    pub(crate) fn everything(&self) -> (InterfaceSelection, Vec<String>) {
        let mut excluded = Vec::new();
        let mut included = BTreeSet::new();

        // Start from every crate marked for inclusion, noting each manifest that fails to
        // parse.
        for name in self.crates.keys() {
            match self.parsed_crate(name) {
                Ok(parsed) if parsed.include => {
                    included.insert(name.clone());
                }
                Ok(_) => {}
                Err(err) => excluded.push(format!("`{name}`, {err}")),
            }
        }

        // Crates generated before rosidl_rust#21 carry
        // `[package.metadata.rclrs] reexport = true` instead of the marker. Their code
        // works the same, so a `*` dependency is included without it.
        let mut pending: VecDeque<String> = included.iter().cloned().collect();

        while let Some(package) = pending.pop_front() {
            for dependency in &self.included_crate(&package).dependencies {
                // A dependency whose manifest cannot be parsed was already reported above,
                // and `drop_unexposable` then drops `package` for lacking it.
                if self.crates.contains_key(dependency)
                    && self.parsed_crate(dependency).is_ok()
                    && included.insert(dependency.clone())
                {
                    pending.push_back(dependency.clone());
                }
            }
        }

        excluded.extend(self.drop_unexposable(&mut included));

        let interface_selection = self.build_selection(included);

        (interface_selection, excluded)
    }

    /// Turn included package names into a selection.
    fn build_selection(&self, included: BTreeSet<String>) -> InterfaceSelection {
        let packages = included
            .into_iter()
            .map(|name| {
                let installed = &self.crates[&name];
                let parsed = self.included_crate(&name);

                SelectedInterface {
                    rust_dir: installed.rust_dir.clone(),
                    cargo_toml: installed.cargo_toml.clone(),
                    dependencies: parsed.dependencies.clone(),
                    name,
                }
            })
            .collect();

        InterfaceSelection::new(packages)
    }

    /// Return the `share/<package>/rust/Cargo.toml` manifests installed under `prefix`.
    fn installed_manifests(prefix: &Path) -> Vec<PathBuf> {
        let Ok(packages) = fs::read_dir(prefix.join("share")) else {
            return Vec::new();
        };

        packages
            .filter_map(Result::ok)
            .map(|package| package.path().join("rust").join("Cargo.toml"))
            .filter(|cargo_toml| cargo_toml.is_file())
            .collect()
    }

    /// Remove from `included` the packages `ros_env` cannot expose, and return why for each:
    /// a name that is not a valid module name, or a dependency missing from `included`.
    fn drop_unexposable(&self, included: &mut BTreeSet<String>) -> Vec<String> {
        let mut excluded = Vec::new();

        // Drop packages whose names are not valid Rust module names.
        included.retain(|package| {
            let valid = is_module_name(package);

            if !valid {
                excluded.push(format!(
                    "`{package}`, its name is not a valid Rust module name"
                ));
            }

            valid
        });

        // Dropping a package strands the packages that depend on it, so repeat until every
        // remaining package has all its dependencies.
        loop {
            let stranded: Vec<(String, String)> = included
                .iter()
                .filter_map(|package| {
                    let parsed = self.included_crate(package);

                    let missing_dep = parsed
                        .dependencies
                        .iter()
                        .find(|dep| !included.contains(dep.as_str()))?;

                    Some((package.clone(), missing_dep.clone()))
                })
                .collect();

            if stranded.is_empty() {
                break;
            }

            for (package, dependency) in stranded {
                included.remove(&package);

                excluded.push(format!(
                    "`{package}`, it needs `{dependency}`, which is not available"
                ));
            }
        }

        excluded
    }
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

    /// Ask Cargo to rerun when any selected generated manifest or source changes.
    pub(crate) fn rerun_if_sources_change(&self) {
        for pkg in &self.packages {
            rerun_if_path_changed(&pkg.cargo_toml);
            let src_dir = pkg.rust_dir.join("src");

            // Cargo treats a missing path as always changed, which would rerun this
            // script on every build.
            if src_dir.is_dir() {
                rerun_if_path_changed(src_dir);
            }
        }
    }
}

/// A single generated interface package ready for codegen.
pub(crate) struct SelectedInterface {
    /// The package name, which is also the name of its module in `ros_env`.
    pub(crate) name: String,
    /// The installed crate, `<prefix>/share/<package>/rust`.
    pub(crate) rust_dir: PathBuf,
    /// The installed crate's manifest, watched for changes.
    pub(crate) cargo_toml: PathBuf,
    /// Interface packages this one refers to through `use crate::<dependency>`.
    pub(crate) dependencies: Vec<String>,
}

/// An installed crate discovered at `<prefix>/share/<package>/rust/Cargo.toml`.
struct InstalledCrate {
    /// The crate's root directory, `<prefix>/share/<package>/rust`.
    rust_dir: PathBuf,
    /// The crate's manifest, `<rust_dir>/Cargo.toml`.
    cargo_toml: PathBuf,
    /// What `ros-env` reads from the manifest, or why it cannot be parsed, once it was
    /// first needed.
    parsed: OnceCell<Result<ParsedGeneratedCrate, String>>,
}

impl InstalledCrate {
    /// Return the package name, from the crate's directory `<prefix>/share/<package>/rust`.
    fn package_name(&self) -> &str {
        self.rust_dir
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str())
            .expect("AMENT package directory should be <prefix>/share/<package>/rust")
    }

    /// Return what `ros-env` reads from the manifest, parsing it the first time, or fail
    /// with its path if it cannot be parsed.
    fn parsed(&self) -> Result<&ParsedGeneratedCrate, String> {
        self.parsed
            .get_or_init(|| {
                let manifest = Manifest::from_path(&self.cargo_toml).map_err(|err| {
                    format!(
                        "failed to parse generated manifest `{}`: {err}",
                        self.cargo_toml.display()
                    )
                })?;

                Ok(ParsedGeneratedCrate::from_manifest(&manifest))
            })
            .as_ref()
            .map_err(String::clone)
    }
}

/// What `ros-env` reads from the manifest of an installed crate.
struct ParsedGeneratedCrate {
    /// Whether the crate is marked with `[package.metadata.ros-env] include = true`, which
    /// `rosidl_generator_rs` adds to the crates it generates.
    include: bool,
    /// The interface packages it depends on, sorted and without duplicates.
    dependencies: Vec<String>,
}

impl ParsedGeneratedCrate {
    /// Read the `include` marker and the interface dependencies from a crate's manifest.
    fn from_manifest(manifest: &Manifest) -> Self {
        // A missing or non-boolean `[package.metadata.ros-env] include` counts as `false`.
        let include = manifest
            .package
            .as_ref()
            .and_then(|pkg| pkg.metadata.as_ref())
            .and_then(|metadata| metadata.get(METADATA_TABLE))
            .and_then(|table| table.get("include"))
            .and_then(|val| val.as_bool())
            .unwrap_or(false);

        // The `*` dependencies are assumed to be the other interface packages the crate's code
        // refers to.
        let mut dependencies: Vec<String> = manifest
            .dependencies
            .iter()
            .filter(|(_, version)| version.req() == "*")
            .map(|(name, _)| name.to_owned())
            .collect();

        dependencies.sort();
        dependencies.dedup();

        Self {
            include,
            dependencies,
        }
    }
}

/// Return whether `name` can name a module of `ros_env`: an ASCII letter or `_`, then
/// ASCII letters, digits and `_`.
fn is_module_name(name: &str) -> bool {
    let mut characters = name.chars();

    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}
