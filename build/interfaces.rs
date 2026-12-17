//! Finds the generated interface crates installed on `AMENT_PREFIX_PATH` and selects
//! the ones `ros_env` exposes: every one, or those that `ROS_ENV_INTERFACES` or the
//! consuming Cargo workspace requests.
//!
//! The types follow a package from request to codegen:
//!
//! - [`EnvironmentRequests`] is what `ROS_ENV_INTERFACES` asks for: every package, or
//!   [`InterfaceRequests`] naming the packages and who requested each.
//! - [`WorkspaceRequests`] is what the consuming Cargo workspace and its dependencies
//!   declare in [`RosEnvMetadata`] tables, also as [`InterfaceRequests`], required only
//!   for the members a [`WorkspaceScope`] puts in the build. When they cannot be read, a
//!   [`SelectionError`] says whether to fail or to fall back to every package.
//! - [`InterfaceRegistry`] indexes the crates on `AMENT_PREFIX_PATH` by package name, each
//!   an [`InstalledCrate`] from the first prefix that provides it, which knows where its
//!   files are.
//! - [`ParsedGeneratedCrate`] is what an installed crate reads from its manifest, its
//!   `include` marker and dependencies, parsed only once the crate is considered.
//! - [`InterfaceSelection`] is the result, a [`SelectedInterface`] for each package
//!   `ros_env` exposes, combining the location and the dependencies for codegen.

use super::cargo::{
    CARGO_WORKSPACE_DIR_ENV_VAR, CargoMetadata, CargoPackage, ConsumerWorkspace, Features,
    canonical_or_self, rerun_if_path_changed, self_manifest_path,
};
use ament_rs::{AMENT_PREFIX_PATH_ENV_VAR, search_paths::get_search_paths};
use cargo_toml::{Manifest, Resolver};
use serde::Deserialize;
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::env::{self, VarError};
use std::fs;
use std::path::{Path, PathBuf};

/// The table under `[package.metadata]` and `[workspace.metadata]` that `ros-env` reads.
pub(crate) const METADATA_TABLE: &str = "ros-env";
/// The key of the `ros-env` metadata table listing the interfaces a package or
/// workspace needs.
pub(crate) const METADATA_KEY: &str = "interfaces";
/// The key of the `ros-env` metadata table listing the interfaces a package or
/// workspace needs only for tests. A member using it must enable the `dev-interfaces`
/// feature of `ros-env` in its `[dev-dependencies]`.
pub(crate) const DEV_METADATA_KEY: &str = "dev-interfaces";
/// Names the interface packages to include. It takes precedence over what the consuming
/// workspace declares.
pub(crate) const ROS_ENV_INTERFACES_ENV_VAR: &str = "ROS_ENV_INTERFACES";
/// Names the workspace members a build is for, which Cargo does not tell build scripts.
pub(crate) const ROS_ENV_PACKAGES_ENV_VAR: &str = "ROS_ENV_PACKAGES";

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
    /// broken package elsewhere on `AMENT_PREFIX_PATH` does not affect the build. Returns
    /// the selection and a warning for each optional request that had to be skipped.
    pub(crate) fn resolve(
        &self,
        requests: &InterfaceRequests,
    ) -> Result<(InterfaceSelection, Vec<String>), String> {
        let (requested, mut missing) = self.installed_requests(&requests.required)?;
        let (mut included, missing_dependencies) = self.with_dependencies(requested)?;

        // Missing packages, requested or needed by one, are reported together.
        missing.extend(missing_dependencies.iter().map(|missing| {
            format!(
                "  - `{}`, required by interface package `{}`",
                missing.dependency, missing.required_by
            )
        }));

        fail_if_missing(missing)?;

        // Optional requests are included only with everything they need.
        let mut warnings = Vec::new();

        for (interface, requesters) in &requests.optional {
            if included.contains(interface) {
                continue;
            }

            match self.resolve_optional_closure(interface) {
                Ok(closure) => included.extend(closure),
                Err(reason) => warnings.push(format!(
                    "skipping optional interface `{interface}` (requested by {}): {reason}",
                    requested_by(requesters)
                )),
            }
        }

        // Requests are validated when parsed, but their dependencies are not.
        if let Some(package) = included.iter().find(|package| !is_module_name(package)) {
            return Err(format!(
                "interface package `{package}` cannot be exposed, its name is not a valid \
                 Rust module name"
            ));
        }

        Ok((self.build_selection(included), warnings))
    }

    /// Return `root` and its transitive `*` dependencies, or why they cannot all be
    /// included.
    fn resolve_optional_closure(&self, root: &str) -> Result<BTreeSet<String>, String> {
        let Some(installed) = self.crates.get(root) else {
            return Err(format!("not found on {AMENT_PREFIX_PATH_ENV_VAR}"));
        };

        if !self.parsed_crate(root)?.include {
            return Err(format!(
                "`{}` is not marked with `[package.metadata.{METADATA_TABLE}] include = true`",
                installed.rust_dir.display()
            ));
        }

        // Give up on the first dependency that cannot be included.
        let (closure, missing) = self.with_dependencies(BTreeSet::from([root.to_owned()]))?;

        if let Some(missing) = missing.first() {
            return Err(format!(
                "needs `{}` (required by `{}`), which is not on {AMENT_PREFIX_PATH_ENV_VAR}",
                missing.dependency, missing.required_by
            ));
        }

        if let Some(package) = closure.iter().find(|package| !is_module_name(package)) {
            return Err(format!(
                "depends on `{package}`, which is not a valid Rust module name"
            ));
        }

        Ok(closure)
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
            Self::Packages(requests) => registry.resolve(requests),
            Self::Everything => Self::select_everything(registry),
        }
    }

    /// Parse a list of package names, rejecting `*` among them and names that cannot be
    /// interface packages.
    fn parse_packages(value: &str) -> Result<Self, String> {
        let declaration = format!("`{ROS_ENV_INTERFACES_ENV_VAR}`");
        let mut requests = InterfaceRequests::default();

        for name in list_items(value) {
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

/// Interface requests declared by the consuming Cargo workspace and its dependencies.
pub(crate) struct WorkspaceRequests {
    /// The workspace root as `cargo metadata` reports it.
    workspace_root: PathBuf,
    /// The manifests of the members and of path dependencies, watched so that a changed
    /// declaration reruns the build script.
    local_manifests: Vec<PathBuf>,
    /// What the workspace and its dependencies declare.
    requests: InterfaceRequests,
    /// Whether the workspace declares anything, `dev-interfaces` included.
    declares: bool,
    /// Whether this is a build of tests, which includes `dev-interfaces` and what the
    /// members' dev-dependencies declare.
    include_dev_interfaces: bool,
    /// Whether `dev-interfaces` were added to the requests.
    has_dev_requests: bool,
    /// The ids of the members the build is for. What the others declare is optional.
    scoped: HashSet<String>,
    /// Whether the build is for every member of a workspace that has several.
    several_members_in_scope: bool,
    /// Whether what the dependencies declare was added, which makes the lockfile worth
    /// watching too.
    dependencies_added: bool,
}

impl WorkspaceRequests {
    /// Read what the consuming workspace and its dependencies declare, requiring what the
    /// members in `packages` declare, or return why it is not selected. Once the workspace
    /// has opted in by declaring interfaces itself, problems are errors. Returns warnings
    /// for metadata keys this `ros-env` does not know. The members' `dev-interfaces` count
    /// when `include_dev_interfaces` is set.
    pub(crate) fn load(
        packages: Option<WorkspaceScope>,
        include_dev_interfaces: bool,
    ) -> Result<(Self, Vec<String>), SelectionError> {
        let workspace = ConsumerWorkspace::locate()?.ok_or(Fallback::Unlocated)?;

        let metadata = match workspace.load_manifests() {
            Ok(metadata) => metadata,
            // A guess from `OUT_DIR` can land on an unrelated, even broken, manifest.
            Err(_) if workspace.is_guess() => return Err(Fallback::Unlocated.into()),
            Err(err) => return Err(Fallback::Unreadable(err).into()),
        };

        // A root guessed from `OUT_DIR` must be the workspace that builds into it.
        if !workspace.is_built_by(&metadata) {
            return Err(Fallback::Unlocated.into());
        }

        // Which members the build is for, whose declarations are then required.
        let scope = WorkspaceScope::for_build(packages, &workspace, &metadata);

        let mut requests = Self::from_metadata(&metadata, include_dev_interfaces, &scope)?;

        // A workspace that declares nothing gets everything, as before selection existed.
        if !requests.declares() {
            requests.rerun_if_declarations_change();

            return Err(Fallback::NothingDeclared.into());
        }

        // The workspace asked for selection, so from here on problems are errors.
        let warnings = requests.load_dependency_requests(&workspace)?;
        requests.rerun_if_declarations_change();

        Ok((requests, warnings))
    }

    /// Collect the interfaces declared in `[workspace.metadata.ros-env]` and in the
    /// `[package.metadata.ros-env]` of every workspace member, `dev-interfaces` included with
    /// `include_dev_interfaces`.
    ///
    /// Needs only `cargo metadata --no-deps`, so it is cheap enough to tell whether the
    /// workspace opted in to selection at all.
    pub(crate) fn from_metadata(
        metadata: &CargoMetadata,
        include_dev_interfaces: bool,
        scope: &WorkspaceScope,
    ) -> Result<Self, String> {
        // A workspace that declares nothing ignores `ROS_ENV_PACKAGES`, even a wrong one.
        let (scoped, scope_error) = match scope.members(metadata) {
            Ok(scoped) => (scoped, None),
            Err(err) => (WorkspaceScope::AllMembers.members(metadata)?, Some(err)),
        };

        let mut workspace = Self {
            workspace_root: metadata.workspace_root.clone(),
            local_manifests: Vec::new(),
            requests: InterfaceRequests::default(),
            declares: false,
            include_dev_interfaces,
            has_dev_requests: false,
            several_members_in_scope: !matches!(scope, WorkspaceScope::Packages(_))
                && scoped.len() > 1,
            scoped,
            dependencies_added: false,
        };

        // The workspace's own declarations are for every member.
        let declared = RosEnvMetadata::parse(
            metadata.metadata.as_ref(),
            &format!("`[workspace.metadata.{METADATA_TABLE}]`"),
        )?;

        workspace.add_declared(declared, "the workspace", true);

        // Then what each member declares, required only when the build is for that member.
        for pkg in metadata.members() {
            workspace.add_member(pkg)?;
        }

        match scope_error {
            Some(err) if workspace.declares => Err(err),
            _ => Ok(workspace),
        }
    }

    /// Return whether the workspace declares interfaces and so opted in to selection.
    ///
    /// A workspace declaring only `dev-interfaces` opts in too, also for the builds that
    /// leave them out.
    pub(crate) fn declares(&self) -> bool {
        self.declares
    }

    /// Notes to add to an error resolving the requests, each on its own line.
    pub(crate) fn resolve_error_notes(&self) -> String {
        let mut notes = String::new();

        if let Some(note) = self.dev_interfaces_note() {
            notes.push_str(&format!("\n{note}"));
        }

        if self.several_members_in_scope {
            notes.push_str(&format!(
                "\nnote: Cargo does not tell `ros-env` which packages it builds, so what every \
                 workspace member declares is required. To build some members only, name \
                 them in `{ROS_ENV_PACKAGES_ENV_VAR}`, as in \
                 `{ROS_ENV_PACKAGES_ENV_VAR}=<pkg> cargo build -p <pkg>`."
            ));
        }

        notes
    }

    /// Explain why a build that is not for tests may include `dev-interfaces`.
    fn dev_interfaces_note(&self) -> Option<String> {
        let manifest = self.workspace_root.join("Cargo.toml");

        let virtual_resolver_v1 = Manifest::from_path(&manifest).is_ok_and(|manifest| {
            manifest.package.is_none()
                && manifest.workspace.is_some_and(|workspace| {
                    matches!(workspace.resolver, None | Some(Resolver::V1))
                })
        });

        (self.has_dev_requests && virtual_resolver_v1).then(|| {
            format!(
                "note: the virtual workspace `{}` does not set `resolver = \"2\"`, so Cargo \
                 enables the `dev-interfaces` feature during `cargo build` as well as \
                 `cargo test`. Add `resolver = \"2\"` under `[workspace]`.",
                manifest.display()
            )
        })
    }

    /// Select what the workspace and its dependencies declare from `registry`. Returns the
    /// selection and a warning for each optional request that had to be skipped.
    pub(crate) fn select(
        &self,
        registry: &InterfaceRegistry,
    ) -> Result<(InterfaceSelection, Vec<String>), String> {
        registry
            .resolve(self.requests())
            .map_err(|err| format!("{err}{}", self.resolve_error_notes()))
    }

    /// Return the workspace root as Cargo reported it.
    pub(crate) fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Return the local manifests whose declarations were read: the members' and those of
    /// path dependencies. Registry manifests never change.
    pub(crate) fn local_manifests(&self) -> &[PathBuf] {
        &self.local_manifests
    }

    /// Return what the workspace and, after `add_dependency_requests`, its dependencies
    /// declare, each interface with who declared it.
    pub(crate) fn requests(&self) -> &InterfaceRequests {
        &self.requests
    }

    /// Check that `workspace` is the one building this `ros-env`, and add what its
    /// dependencies declare. Returns warnings for metadata keys this `ros-env` does not
    /// know.
    fn load_dependency_requests(
        &mut self,
        workspace: &ConsumerWorkspace,
    ) -> Result<Vec<String>, SelectionError> {
        // Without default features, this `ros-env` may not be in the graph at all.
        let all_features_graph = workspace.load_graph(Features::All)?;

        let ros_env_id = match all_features_graph.ros_env_package_id(&self_manifest_path()) {
            Ok(id) => id,
            // Several workspaces can share a target directory, and the one owning it does
            // not use this `ros-env`.
            Err(_) if workspace.is_guess() => return Err(Fallback::Unlocated.into()),
            Err(err) => return Err(err.into()),
        };

        let default_graph = workspace.load_graph(Features::Default)?;

        Ok(self.add_dependency_requests(&default_graph, &all_features_graph, &ros_env_id)?)
    }

    /// Add what the dependencies of the workspace members declare, from the dependency
    /// graphs resolved with default features and with `--all-features`, in which this
    /// `ros-env` has the package id `ros_env_id`.
    ///
    /// Only packages that depend on this `ros-env`, directly or not, and that are built
    /// for the members count. The members' dev-dependencies only count when building
    /// tests. Packages that only count once non-default features are enabled make
    /// optional requests. The `dev-interfaces` of dependencies never count. Returns
    /// warnings for metadata keys this `ros-env` does not know.
    pub(crate) fn add_dependency_requests(
        &mut self,
        default_graph: &CargoMetadata,
        all_features_graph: &CargoMetadata,
        ros_env_id: &str,
    ) -> Result<Vec<String>, String> {
        // Only crates that depend on THIS `ros-env` declare interfaces for it. This leaves
        // out crates using a semver-incompatible `ros-env`, which builds its own set. What
        // counts with default features for the members in scope is required. What only
        // counts with every feature enabled, or for other members, is optional.
        let dev = self.include_dev_interfaces;

        let required =
            default_graph.dependents_built_by_members(ros_env_id, Some(&self.scoped), dev)?;

        let declaring = all_features_graph.dependents_built_by_members(ros_env_id, None, dev)?;

        let members: HashSet<&str> = all_features_graph
            .workspace_members
            .iter()
            .map(String::as_str)
            .collect();

        let mut warnings = Vec::new();

        for pkg in &all_features_graph.packages {
            let id = pkg.id.as_str();

            // Members were read already, from their own manifests, but one the build is
            // not for may still be a dependency of one it is for.
            if members.contains(id) {
                if required.contains(id) && !self.scoped.contains(id) {
                    for interface in RosEnvMetadata::of_package(pkg)?.interfaces {
                        self.requests.add_required(interface, &pkg.name);
                    }
                }

                continue;
            }

            if !declaring.contains(id) {
                continue;
            }

            // Path dependencies can change, so their manifests are watched too.
            if pkg.source.is_none() {
                self.local_manifests.push(pkg.manifest_path.clone());
            }

            let (declared, unknown_keys) = RosEnvMetadata::of_dependency(pkg)?;
            warnings.extend(unknown_keys);

            for interface in declared.interfaces {
                if required.contains(id) {
                    self.requests.add_required(interface, &pkg.name);
                } else {
                    self.requests.add_optional(interface, &pkg.name);
                }
            }
        }

        self.dependencies_added = true;

        Ok(warnings)
    }

    /// Ask Cargo to rerun when the workspace manifest or one of the local manifests
    /// changes, so a declaration that is added, changed or removed takes effect. Once what
    /// the dependencies declare was added, also when the lockfile changes, since the
    /// dependencies declare interfaces too.
    ///
    /// `.cargo/config.toml` is deliberately NOT watched: tools such as `colcon-ros-cargo
    /// --cargo-config-per-package` rewrite it unconditionally on every build.
    ///
    /// Paths that do not exist are skipped. Cargo treats a missing `rerun-if-changed` path
    /// as always changed, which would rebuild `ros-env` and its dependents on every build.
    pub(crate) fn rerun_if_declarations_change(&self) {
        let root = self.workspace_root();
        let lockfile = self.dependencies_added.then(|| root.join("Cargo.lock"));

        let watched: BTreeSet<PathBuf> = std::iter::once(root.join("Cargo.toml"))
            .chain(lockfile)
            .chain(self.local_manifests().iter().cloned())
            .filter(|path| path.is_file())
            .collect();

        for path in watched {
            rerun_if_path_changed(path);
        }
    }

    /// Add what the workspace member `pkg` declares in its own manifest, which is watched,
    /// required only when the build is for `pkg`. Fails when it declares `dev-interfaces` without enabling the `dev-interfaces`
    /// feature of `ros-env` for its tests.
    fn add_member(&mut self, pkg: &CargoPackage) -> Result<(), String> {
        self.local_manifests.push(pkg.manifest_path.clone());
        let declared = RosEnvMetadata::of_package(pkg)?;

        // Enabling the feature for a normal dependency would add the `dev-interfaces` to
        // every build, so only `[dev-dependencies]` count.
        if !declared.dev_interfaces.is_empty()
            && !pkg.enables_for_tests("ros-env", DEV_METADATA_KEY)
        {
            return Err(format!(
                "`{}` declares `{DEV_METADATA_KEY}` in `[package.metadata.{METADATA_TABLE}]` \
                 but does not enable the `{DEV_METADATA_KEY}` feature of `ros-env` for its \
                 tests. Add it under `[dev-dependencies]`:\n\n    \
                 [dev-dependencies]\n    \
                 ros-env = {{ version = \"...\", features = [\"{DEV_METADATA_KEY}\"] }}",
                pkg.name
            ));
        }

        let required = self.scoped.contains(&pkg.id);
        self.add_declared(declared, &pkg.name, required);

        Ok(())
    }

    /// Add the interfaces of one declaration by `requester`, and its `dev-interfaces` too
    /// when building tests. They are required with `required`, else optional.
    fn add_declared(&mut self, declared: RosEnvMetadata, requester: &str, required: bool) {
        self.declares |= !declared.interfaces.is_empty() || !declared.dev_interfaces.is_empty();
        let mut interfaces = declared.interfaces;

        if self.include_dev_interfaces {
            self.has_dev_requests |= !declared.dev_interfaces.is_empty();
            interfaces.extend(declared.dev_interfaces);
        }

        for interface in interfaces {
            if required {
                self.requests.add_required(interface, requester);
            } else {
                self.requests.add_optional(interface, requester);
            }
        }
    }
}

/// Why [`WorkspaceRequests::load`] returns no requests.
pub(crate) enum SelectionError {
    /// Include every generated interface package instead, as `ros-env` did before
    /// selection existed.
    Fallback(Fallback),
    /// Fail the build with this message.
    Fatal(String),
}

impl From<Fallback> for SelectionError {
    fn from(fallback: Fallback) -> Self {
        Self::Fallback(fallback)
    }
}

impl From<String> for SelectionError {
    fn from(message: String) -> Self {
        Self::Fatal(message)
    }
}

/// Why the interfaces the consuming workspace declares are not selected, so that every
/// generated interface package is included instead.
pub(crate) enum Fallback {
    /// Neither `CARGO_WORKSPACE_DIR` nor `OUT_DIR` locates the workspace, or the one
    /// guessed from `OUT_DIR` is not building this `ros-env`.
    Unlocated,
    /// The workspace's manifests could not be read, for this reason.
    Unreadable(String),
    /// The workspace does not declare any interfaces, so it did not opt in to selection.
    NothingDeclared,
}

impl Fallback {
    /// Return the warning that explains this fallback, if it needs one.
    pub(crate) fn warning(&self) -> Option<String> {
        match self {
            Self::Unreadable(err) => Some(format!(
                "{err}\nIncluding every generated interface package instead."
            )),
            Self::Unlocated => Some(format!(
                "could not locate the consuming Cargo workspace from OUT_DIR, so every \
                 generated interface package on {AMENT_PREFIX_PATH_ENV_VAR} is included. To \
                 have the interfaces your workspace declares selected when building with an \
                 external target directory, set `{CARGO_WORKSPACE_DIR_ENV_VAR}` (e.g. \
                 `{{ value = \"\", relative = true }}` in your package or workspace \
                 `.cargo/config.toml`) or `{ROS_ENV_INTERFACES_ENV_VAR}`."
            )),
            Self::NothingDeclared => None,
        }
    }
}

/// The workspace members a build is for. What the others declare is optional: included
/// when installed and skipped with a warning when not.
pub(crate) enum WorkspaceScope {
    /// Every member, since Cargo does not tell build scripts which packages it builds.
    AllMembers,
    /// The member in this directory, which `CARGO_WORKSPACE_DIR` names.
    MemberDir(PathBuf),
    /// The members named in `ROS_ENV_PACKAGES`.
    Packages(BTreeSet<String>),
}

impl WorkspaceScope {
    /// Read `ROS_ENV_PACKAGES`, a comma or whitespace separated list of workspace members.
    ///
    /// Returns `None` when the variable is unset or blank.
    pub(crate) fn packages_from_env() -> Option<Result<Self, String>> {
        match env::var(ROS_ENV_PACKAGES_ENV_VAR) {
            Ok(value) => Self::parse_packages(&value),
            Err(VarError::NotPresent) => None,
            Err(VarError::NotUnicode(_)) => Some(Err(format!(
                "`{ROS_ENV_PACKAGES_ENV_VAR}` is not valid UTF-8"
            ))),
        }
    }

    /// Pure parser for `ROS_ENV_PACKAGES`, testable without mutating process env.
    pub(crate) fn parse_packages(value: &str) -> Option<Result<Self, String>> {
        if value.trim().is_empty() {
            return None;
        }

        let packages: BTreeSet<String> = list_items(value).map(str::to_owned).collect();

        if packages.is_empty() {
            return Some(Err(format!(
                "`{ROS_ENV_PACKAGES_ENV_VAR}` names no workspace packages"
            )));
        }

        Some(Ok(Self::Packages(packages)))
    }

    /// Return the members a build is for: those `packages` names, from `ROS_ENV_PACKAGES`,
    /// or else the member whose directory `CARGO_WORKSPACE_DIR` names, or else every member
    /// of the workspace that `metadata` describes.
    pub(crate) fn for_build(
        packages: Option<Self>,
        workspace: &ConsumerWorkspace,
        metadata: &CargoMetadata,
    ) -> Self {
        match packages {
            Some(scope) => scope,
            // `CARGO_WORKSPACE_DIR` naming a member, from the member's `.cargo/config.toml`
            // for instance, means the build is for that member.
            None if !workspace.is_guess()
                && canonical_or_self(workspace.root())
                    != canonical_or_self(&metadata.workspace_root) =>
            {
                Self::MemberDir(workspace.root().to_path_buf())
            }
            None => Self::AllMembers,
        }
    }

    /// Return the package ids of the members in scope. Fails when `ROS_ENV_PACKAGES` names
    /// a package that is not a member.
    fn members(&self, metadata: &CargoMetadata) -> Result<HashSet<String>, String> {
        let members: Vec<&CargoPackage> = metadata.members().collect();

        let in_scope = match self {
            Self::AllMembers => members,
            Self::MemberDir(dir) => Self::members_in_dir(members, dir),
            Self::Packages(names) => Self::named_members(members, names, metadata)?,
        };

        Ok(in_scope.into_iter().map(|pkg| pkg.id.clone()).collect())
    }

    /// Return the `members` whose manifest is in `dir`. A directory without a member of
    /// its own scopes nothing out, so then every member is returned.
    fn members_in_dir<'a>(members: Vec<&'a CargoPackage>, dir: &Path) -> Vec<&'a CargoPackage> {
        let dir = canonical_or_self(dir);

        let in_dir: Vec<&CargoPackage> = members
            .iter()
            .copied()
            .filter(|pkg| {
                pkg.manifest_path
                    .parent()
                    .is_some_and(|parent| canonical_or_self(parent) == dir)
            })
            .collect();

        if in_dir.is_empty() { members } else { in_dir }
    }

    /// Return the `members` that `names` names. Every name must be a member of the workspace
    /// `metadata` describes, so a typo fails instead of leaving the scope empty.
    fn named_members<'a>(
        members: Vec<&'a CargoPackage>,
        names: &BTreeSet<String>,
        metadata: &CargoMetadata,
    ) -> Result<Vec<&'a CargoPackage>, String> {
        let unknown: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !members.iter().any(|pkg| pkg.name == *name))
            .collect();

        if !unknown.is_empty() {
            let mut valid: Vec<&str> = members.iter().map(|pkg| pkg.name.as_str()).collect();
            valid.sort_unstable();

            return Err(format!(
                "`{ROS_ENV_PACKAGES_ENV_VAR}` names {}, which are not members of the \
                 workspace `{}`. Its members are {}.",
                unknown.join(", "),
                metadata.workspace_root.display(),
                valid.join(", ")
            ));
        }

        Ok(members
            .into_iter()
            .filter(|pkg| names.contains(&pkg.name))
            .collect())
    }
}

/// Interface packages requested by name, each with the names of whoever requested it so
/// errors can point back at them.
///
/// A missing required package fails the build. Optional requests come from dependencies
/// that are only built with non-default features: they are included when available and
/// skipped with a warning when not. A package requested both ways is required.
#[derive(Debug, Default)]
pub(crate) struct InterfaceRequests {
    /// Packages the build fails without, each with its requesters.
    required: BTreeMap<String, BTreeSet<String>>,
    /// Packages included only when they and their dependencies are installed, each with
    /// its requesters. Never also in `required`.
    optional: BTreeMap<String, BTreeSet<String>>,
}

impl InterfaceRequests {
    /// Return whether no ROS interfaces were requested.
    pub(crate) fn is_empty(&self) -> bool {
        self.required.is_empty() && self.optional.is_empty()
    }

    /// Require `interface`, recording `requester` as one who asked for it. An optional
    /// request for it becomes required and keeps its requesters.
    pub(crate) fn add_required(
        &mut self,
        interface: impl Into<String>,
        requester: impl Into<String>,
    ) {
        let interface = interface.into();
        let requesters = self.required.entry(interface.clone()).or_default();
        requesters.insert(requester.into());

        if let Some(optional_requesters) = self.optional.remove(&interface) {
            requesters.extend(optional_requesters);
        }
    }

    /// Request `interface` optionally, recording `requester` as one who asked for it. When
    /// it is already required, only the requester is added.
    pub(crate) fn add_optional(
        &mut self,
        interface: impl Into<String>,
        requester: impl Into<String>,
    ) {
        let interface = interface.into();

        let requesters = match self.required.get_mut(&interface) {
            Some(requesters) => requesters,
            None => self.optional.entry(interface).or_default(),
        };

        requesters.insert(requester.into());
    }
}

/// Schema for `[package.metadata.ros-env]` and `[workspace.metadata.ros-env]`.
///
/// Unknown fields are rejected in the consuming workspace so typos such as
/// `interface = [...]` fail immediately instead of silently producing an incomplete
/// `ros_env`. Dependencies may use keys that a later `ros-env` added, so there they are
/// only warned about, see [`KNOWN_METADATA_KEYS`].
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RosEnvMetadata {
    /// The interface packages the package or workspace needs.
    interfaces: Vec<String>,
    /// Only for building tests, see [`DEV_METADATA_KEY`].
    #[serde(rename = "dev-interfaces")]
    dev_interfaces: Vec<String>,
    /// The marker on generated interface crates themselves.
    #[serde(rename = "include")]
    _include: Option<bool>,
}

impl RosEnvMetadata {
    /// Parse the `ros-env` table in the manifest of the workspace member `pkg`, rejecting
    /// unknown keys and invalid package names.
    fn of_package(pkg: &CargoPackage) -> Result<Self, String> {
        Self::parse(pkg.metadata.as_ref(), &Self::package_table(&pkg.name))
    }

    /// Parse the `ros-env` table in the manifest of the dependency `pkg`, without its
    /// `dev-interfaces`. Keys this `ros-env` does not know are left out with a warning,
    /// which is returned, since a newer `ros-env` may support them.
    fn of_dependency(pkg: &CargoPackage) -> Result<(Self, Option<String>), String> {
        let declaration = Self::package_table(&pkg.name);
        let mut warning = None;

        let metadata = pkg.metadata.as_ref().map(|metadata| {
            let (mut known, unknown) = Self::without_unknown_keys(metadata);

            // Only for the dependency's own tests, so not even checked.
            if let Some(table) = known.get_mut(METADATA_TABLE).and_then(Value::as_object_mut) {
                table.remove(DEV_METADATA_KEY);
            }

            if !unknown.is_empty() {
                warning = Some(format!(
                    "ignoring {declaration} key(s) {}, which this `ros-env` does not know. \
                     A newer `ros-env` may support them.",
                    unknown.join(", ")
                ));
            }

            known
        });

        Ok((Self::parse(metadata.as_ref(), &declaration)?, warning))
    }

    /// Name the `ros-env` table in the manifest of the package `name`, for messages.
    fn package_table(name: &str) -> String {
        format!("`[package.metadata.{METADATA_TABLE}]` in `{name}`")
    }

    /// Parse the `ros-env` table of a package's or workspace's `metadata`, rejecting
    /// unknown keys and invalid package names. `declaration` names the table in errors.
    fn parse(metadata: Option<&Value>, declaration: &str) -> Result<Self, String> {
        let Some(raw) = metadata.and_then(|m| m.get(METADATA_TABLE)) else {
            return Ok(Self::default());
        };

        let mut parsed: Self = serde_json::from_value(raw.clone())
            .map_err(|err| format!("invalid {declaration}: {err}"))?;

        // Validate the names here so that an error names the table they come from.
        parsed.interfaces = parsed
            .interfaces
            .iter()
            .map(|interface| {
                validated_interface(interface, &format!("{declaration} `{METADATA_KEY}`"))
            })
            .collect::<Result<_, _>>()?;

        parsed.dev_interfaces = parsed
            .dev_interfaces
            .iter()
            .map(|interface| {
                validated_interface(interface, &format!("{declaration} `{DEV_METADATA_KEY}`"))
            })
            .collect::<Result<_, _>>()?;

        Ok(parsed)
    }

    /// Split a package's `metadata` into a copy whose `ros-env` table only has keys this
    /// `ros-env` knows, and the unknown keys that were removed.
    fn without_unknown_keys(metadata: &Value) -> (Value, Vec<String>) {
        let mut metadata = metadata.clone();
        let mut unknown = Vec::new();

        if let Some(table) = metadata
            .get_mut(METADATA_TABLE)
            .and_then(Value::as_object_mut)
        {
            unknown = table
                .keys()
                .filter(|key| !KNOWN_METADATA_KEYS.contains(&key.as_str()))
                .map(|key| format!("`{key}`"))
                .collect();

            table.retain(|key, _| KNOWN_METADATA_KEYS.contains(&key.as_str()));
        }

        (metadata, unknown)
    }
}

/// The keys [`RosEnvMetadata`] accepts.
const KNOWN_METADATA_KEYS: &[&str] = &[METADATA_KEY, DEV_METADATA_KEY, "include"];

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

/// The items of a comma or whitespace separated list.
fn list_items(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|item| !item.is_empty())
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
