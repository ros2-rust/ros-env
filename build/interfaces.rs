//! Finds the generated interface crates installed on `AMENT_PREFIX_PATH` and selects
//! the ones `ros_env` exposes: every one, or those that `ROS_ENV_INTERFACES` requests.
//!
//! The types follow a package from request to codegen:
//!
//! - [`EnvironmentRequests`] is what `ROS_ENV_INTERFACES` asks for: every package, or
//!   [`InterfaceRequests`] naming the packages and who requested each.
//! - [`InterfaceRegistry`] indexes the crates on `AMENT_PREFIX_PATH` by package name, each
//!   an [`InstalledCrate`] from the first prefix that provides it, which knows where its
//!   files are.
//! - [`ParsedGeneratedCrate`] is what an installed crate reads from its manifest, its
//!   `include` marker and dependencies, parsed only once the crate is considered.
//! - [`InterfaceSelection`] is the result, a [`SelectedInterface`] for each package
//!   `ros_env` exposes, combining the location and the dependencies for codegen.

use super::cargo::rerun_if_path_changed;
use ament_rs::{AMENT_PREFIX_PATH_ENV_VAR, search_paths::get_search_paths};
use cargo_toml::Manifest;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env::{self, VarError};
use std::fs;
use std::path::{Path, PathBuf};

/// The table under `[package.metadata]` where generated crates carry the `include`
/// marker.
pub(crate) const METADATA_TABLE: &str = "ros-env";
/// Names the interface packages to include instead of every one that is installed.
pub(crate) const ROS_ENV_INTERFACES_ENV_VAR: &str = "ROS_ENV_INTERFACES";

/// Installed crates under `<prefix>/share/<package>/rust/Cargo.toml` after resolving
/// overlay precedence. Each manifest is parsed at most once, when it is first needed.
pub(crate) struct InterfaceRegistry {
    /// The prefixes searched, in `AMENT_PREFIX_PATH` order.
    search_prefixes: Vec<PathBuf>,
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

        Self {
            search_prefixes: prefixes.to_vec(),
            crates,
        }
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

    /// Resolve the requested interfaces plus their transitive `*` dependencies.
    ///
    /// Only the manifests of requested packages and their dependencies are parsed, so a
    /// broken package elsewhere on `AMENT_PREFIX_PATH` does not affect the build.
    pub(crate) fn resolve(
        &self,
        requests: &InterfaceRequests,
    ) -> Result<InterfaceSelection, String> {
        let (requested, mut missing) = self.installed_requests(&requests.required)?;
        let (included, missing_dependencies) = self.with_dependencies(requested)?;

        // Missing packages, requested or needed by one, are reported together.
        missing.extend(missing_dependencies.iter().map(|missing| {
            format!(
                "  - `{}`, required by interface package `{}`",
                missing.dependency, missing.required_by
            )
        }));

        fail_if_missing(missing)?;

        // Requests are validated when parsed, but their dependencies are not.
        if let Some(package) = included.iter().find(|package| !is_module_name(package)) {
            return Err(format!(
                "interface package `{package}` cannot be exposed, its name is not a valid \
                 Rust module name"
            ));
        }

        Ok(self.build_selection(included))
    }

    /// Return the requested packages that are installed, and a line naming each one that
    /// is not and who requested it. Fails listing the requested packages that are installed
    /// but are not generated interface packages.
    fn installed_requests(
        &self,
        required: &BTreeMap<String, BTreeSet<String>>,
    ) -> Result<(BTreeSet<String>, Vec<String>), String> {
        let mut installed = BTreeSet::new();
        let mut missing = Vec::new();
        let mut not_generated = Vec::new();

        for (interface, requesters) in required {
            let Some(installed_crate) = self.crates.get(interface) else {
                missing.push(format!(
                    "  - `{interface}`, requested by {}",
                    requested_by(requesters)
                ));

                continue;
            };

            if self.parsed_crate(interface)?.include {
                installed.insert(interface.clone());
            } else {
                not_generated.push(format!(
                    "  - `{interface}` (requested by {}) is installed at `{}` but is not a \
                     generated interface package (missing `[package.metadata.{METADATA_TABLE}] include = true`)",
                    requested_by(requesters),
                    installed_crate.rust_dir.display()
                ));
            }
        }

        if !not_generated.is_empty() {
            not_generated.sort();

            return Err(format!(
                "the following requested packages are not generated ROS interface crates:\n{}",
                not_generated.join("\n")
            ));
        }

        Ok((installed, missing))
    }

    /// Return `roots` with their transitive `*` dependencies, and each dependency that is
    /// not installed. Fails when a manifest cannot be parsed.
    ///
    /// As in `everything`, dependencies do not need the marker, which crates generated
    /// before rosidl_rust#21 lack.
    fn with_dependencies(
        &self,
        roots: BTreeSet<String>,
    ) -> Result<(BTreeSet<String>, Vec<MissingDependency>), String> {
        let mut pending: VecDeque<String> = roots.iter().cloned().collect();
        let mut included = roots;
        let mut missing = Vec::new();

        while let Some(package) = pending.pop_front() {
            for dependency in &self.parsed_crate(&package)?.dependencies {
                if !self.crates.contains_key(dependency) {
                    missing.push(MissingDependency {
                        dependency: dependency.clone(),
                        required_by: package.clone(),
                    });
                } else if included.insert(dependency.clone()) {
                    pending.push_back(dependency.clone());
                }
            }
        }

        Ok((included, missing))
    }

    /// Include every generated interface package, as `ros-env` did before selection
    /// existed. Returns the selection and a warning for each package left out.
    pub(crate) fn include_everything(&self) -> (InterfaceSelection, Vec<String>) {
        let (selection, excluded) = self.everything();

        let warnings = excluded
            .into_iter()
            .map(|reason| format!("left out {reason}"))
            .collect();

        (selection, warnings)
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

        // Watch every prefix, not only those used, since a missing package may be installed
        // into any of them later.
        let rosidl_index_watch_dirs = self
            .search_prefixes
            .iter()
            .filter_map(|prefix| Self::rosidl_index_watch_dir(prefix))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        InterfaceSelection::new(packages).watching(rosidl_index_watch_dirs)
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

    /// The narrowest existing ament index directory of `prefix` that changes when a generated
    /// interface package is installed into it, without watching all of `<prefix>/share`:
    ///
    /// 1. `rosidl_interfaces/` when present (written only by rosidl, never by cargo-ament-build).
    /// 2. Its parent `resource_index/` when `rosidl_interfaces/` does not exist yet AND
    ///    `rust_packages/` is absent. This catches the first interface package installed into a
    ///    prefix, while avoiding a rebuild on every build from `cargo-ament-build`, which
    ///    recreates `packages/<pkg>` and `rust_packages/<pkg>` after each build.
    /// 3. `ament_index/`, or a completely empty `share/`, before `resource_index/` exists.
    fn rosidl_index_watch_dir(prefix: &Path) -> Option<PathBuf> {
        let share = prefix.join("share");
        let ament_index = share.join("ament_index");
        let resource_index = ament_index.join("resource_index");
        let rosidl_index = resource_index.join("rosidl_interfaces");

        if rosidl_index.is_dir() {
            Some(rosidl_index)
        } else if resource_index.is_dir() {
            (!resource_index.join("rust_packages").is_dir()).then_some(resource_index)
        } else if ament_index.is_dir() {
            Some(ament_index)
        } else if share.is_dir()
            && fs::read_dir(&share)
                .ok()
                .is_some_and(|mut entries| entries.next().is_none())
        {
            Some(share)
        } else {
            None
        }
    }
}

/// The generated interface packages exposed by `ros_env`, sorted by name.
pub(crate) struct InterfaceSelection {
    /// The selected packages, sorted by name.
    packages: Vec<SelectedInterface>,
    /// For each prefix on `AMENT_PREFIX_PATH`, the ament index directory that changes when
    /// an interface package is installed into it, if there is one.
    rosidl_index_watch_dirs: Vec<PathBuf>,
}

impl InterfaceSelection {
    /// Create a selection of `packages`, sorted by name so the generated file does not
    /// depend on the order they were found in.
    pub(crate) fn new(mut packages: Vec<SelectedInterface>) -> Self {
        packages.sort_by(|a, b| a.name.cmp(&b.name));

        Self {
            packages,
            rosidl_index_watch_dirs: Vec::new(),
        }
    }

    /// Also rerun when one of `index_dirs` changes, the ament index directories of the
    /// prefixes that change when an interface package is installed into them.
    pub(crate) fn watching(mut self, index_dirs: Vec<PathBuf>) -> Self {
        self.rosidl_index_watch_dirs = index_dirs;

        self
    }

    /// Return whether no package was selected, which `ROS_ENV_INTERFACES=*` treats as an
    /// error.
    pub(crate) fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// Return the selected packages, sorted by name.
    pub(crate) fn packages(&self) -> &[SelectedInterface] {
        &self.packages
    }

    /// Ask Cargo to rerun when any selected generated manifest or source changes, or when
    /// an interface package is installed into one of the prefixes.
    pub(crate) fn rerun_if_sources_change(&self) {
        for index_dir in &self.rosidl_index_watch_dirs {
            rerun_if_path_changed(index_dir);
        }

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

/// Interface packages named by `ROS_ENV_INTERFACES`.
///
/// Build systems other than Cargo, Bazel's `rules_rust` for instance, know their own
/// dependency graph and can name the packages a build needs here instead of having
/// `ros-env` include everything it finds.
#[derive(Debug)]
pub(crate) enum EnvironmentRequests {
    /// `*`: every generated package on `AMENT_PREFIX_PATH` that can be included.
    Everything,
    /// The packages listed by name, all required.
    Packages(InterfaceRequests),
}

impl EnvironmentRequests {
    /// Read `ROS_ENV_INTERFACES`, a comma or whitespace separated list of packages,
    /// or `*` on its own for everything.
    ///
    /// Returns `None` when the variable is unset or blank.
    pub(crate) fn from_env() -> Option<Result<Self, String>> {
        let value = match env::var(ROS_ENV_INTERFACES_ENV_VAR) {
            Ok(value) => value,
            Err(VarError::NotPresent) => return None,
            Err(VarError::NotUnicode(_)) => {
                return Some(Err(format!(
                    "`{ROS_ENV_INTERFACES_ENV_VAR}` is not valid UTF-8"
                )));
            }
        };

        Self::parse(&value)
    }

    /// Pure parser for `ROS_ENV_INTERFACES`, testable without mutating process env.
    pub(crate) fn parse(value: &str) -> Option<Result<Self, String>> {
        let value = value.trim();

        if value.is_empty() {
            return None;
        }

        if value == "*" {
            return Some(Ok(Self::Everything));
        }

        Some(Self::parse_packages(value))
    }

    /// Select the requested packages from `registry`. Returns the selection and a warning
    /// for each package `*` leaves out, or an error when a named package cannot be
    /// included or `*` finds none that can be.
    pub(crate) fn select(
        &self,
        registry: &InterfaceRegistry,
    ) -> Result<(InterfaceSelection, Vec<String>), String> {
        match self {
            Self::Packages(requests) => Ok((registry.resolve(requests)?, Vec::new())),
            Self::Everything => Self::select_everything(registry),
        }
    }

    /// Parse a list of package names, rejecting `*` among them and names that cannot be
    /// interface packages.
    fn parse_packages(value: &str) -> Result<Self, String> {
        let declaration = format!("`{ROS_ENV_INTERFACES_ENV_VAR}`");
        let mut requests = InterfaceRequests::default();

        for name in value.split(|character: char| character == ',' || character.is_whitespace()) {
            if name.is_empty() {
                continue;
            }

            if name == "*" {
                return Err(format!(
                    "{declaration} combines `*` with package names. `*` already selects \
                     every package, so set it on its own."
                ));
            }

            let interface = validated_interface(name, &declaration)?;
            requests.add_required(interface, ROS_ENV_INTERFACES_ENV_VAR);
        }

        if requests.is_empty() {
            return Err(format!("{declaration} names no interface packages"));
        }

        Ok(Self::Packages(requests))
    }

    /// Include every generated interface package for `*`, failing when none can be
    /// included.
    fn select_everything(
        registry: &InterfaceRegistry,
    ) -> Result<(InterfaceSelection, Vec<String>), String> {
        let context = format!("`{ROS_ENV_INTERFACES_ENV_VAR}=*`");
        let (selection, excluded) = registry.everything();

        if selection.is_empty() {
            let reasons: String = excluded
                .iter()
                .map(|reason| format!("\n  - {reason}"))
                .collect();

            return Err(format!(
                "{context} found no generated interface package on \
                 {AMENT_PREFIX_PATH_ENV_VAR} that can be included.{reasons}\n\
                 Make sure the packages are built and their workspace is sourced."
            ));
        }

        let warnings = excluded
            .iter()
            .map(|reason| format!("{context} left out {reason}"))
            .collect();

        Ok((selection, warnings))
    }
}

/// Interface packages requested by name, each with the names of whoever requested it so
/// errors can point back at them.
#[derive(Debug, Default)]
pub(crate) struct InterfaceRequests {
    /// Packages the build fails without, each with its requesters.
    required: BTreeMap<String, BTreeSet<String>>,
}

impl InterfaceRequests {
    /// Return whether no ROS interfaces were requested.
    pub(crate) fn is_empty(&self) -> bool {
        self.required.is_empty()
    }

    /// Require `interface`, recording `requester` as one who asked for it.
    pub(crate) fn add_required(
        &mut self,
        interface: impl Into<String>,
        requester: impl Into<String>,
    ) {
        self.required
            .entry(interface.into())
            .or_default()
            .insert(requester.into());
    }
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

/// A `*` dependency of an interface package that is not installed.
struct MissingDependency {
    /// The package that is not installed.
    dependency: String,
    /// The interface package that depends on it.
    required_by: String,
}

/// The names of whoever requested a package, separated by commas.
fn requested_by(requesters: &BTreeSet<String>) -> String {
    let names: Vec<&str> = requesters.iter().map(String::as_str).collect();

    names.join(", ")
}

/// Fail when `missing` is not empty, listing one package per line, sorted and without
/// duplicates.
fn fail_if_missing(mut missing: Vec<String>) -> Result<(), String> {
    if missing.is_empty() {
        return Ok(());
    }

    missing.sort();
    missing.dedup();

    Err(format!(
        "the following interface packages were not found on {AMENT_PREFIX_PATH_ENV_VAR}:\n{}\n\
         Make sure the packages are built and their workspace is sourced.",
        missing.join("\n")
    ))
}

/// Return `interface` if it can be an interface package name. Otherwise fail with a
/// message naming `declaration`, with a hint for mistakes such as `-` or a message path.
fn validated_interface(interface: &str, declaration: &str) -> Result<String, String> {
    if is_module_name(interface) {
        return Ok(interface.to_owned());
    }

    if interface.contains('-') {
        let suggested = interface.replace('-', "_");

        if is_module_name(&suggested) {
            return Err(format!(
                "{declaration} asks for `{interface}`, which is not a valid Rust module \
                 name. Did you mean `{suggested}`?"
            ));
        }
    }

    if interface.contains('/') {
        return Err(format!(
            "{declaration} asks for `{interface}`, which looks like a message path rather \
             than a ROS interface package name. Name the package itself, for example `std_msgs`."
        ));
    }

    Err(format!(
        "{declaration} asks for `{interface}`, which is not a valid Rust module name. \
         Interface packages are named like `std_msgs`."
    ))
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
