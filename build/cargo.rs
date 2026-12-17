//! Talks to Cargo: the build script's `cargo::` instructions, its `OUT_DIR`, and the
//! consuming workspace, read with `cargo metadata`.

use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Names the directory of the consuming Cargo workspace or of one of its members, which
/// Cargo does not tell build scripts.
pub(crate) const CARGO_WORKSPACE_DIR_ENV_VAR: &str = "CARGO_WORKSPACE_DIR";
/// Cargo's `net.offline` setting as an environment variable. When it is `true` or `1`,
/// `cargo metadata` is not retried online. Build scripts do not see `--offline` on Cargo's
/// command line, and `net.offline` in a `.cargo/config.toml` reaches `cargo metadata`
/// through the file instead.
pub(crate) const CARGO_NET_OFFLINE_ENV_VAR: &str = "CARGO_NET_OFFLINE";

/// Emit a warning through Cargo. Pass `format_args!(...)` for interpolation.
pub(crate) fn warning(message: impl Display) {
    println!("cargo::warning={message}");
}

/// Ask Cargo to rerun the build script when `path` changes.
pub(crate) fn rerun_if_path_changed(path: impl AsRef<Path>) {
    println!("cargo::rerun-if-changed={}", path.as_ref().display());
}

/// Ask Cargo to rerun the build script when an environment variable changes.
pub(crate) fn rerun_if_environment_changed(variable: impl Display) {
    println!("cargo::rerun-if-env-changed={variable}");
}

/// Return a file path inside this build-script invocation's output directory.
pub(crate) fn output_path(file_name: impl AsRef<Path>) -> PathBuf {
    PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set")).join(file_name)
}

/// Return the path of the `Cargo.toml` of this `ros-env`, the package being built.
pub(crate) fn self_manifest_path() -> PathBuf {
    PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"))
        .join("Cargo.toml")
}

/// The consuming Cargo workspace, which `CARGO_WORKSPACE_DIR` names or `OUT_DIR` suggests.
#[derive(Debug)]
pub(crate) struct ConsumerWorkspace {
    /// The directory of the workspace's `Cargo.toml` or, when `CARGO_WORKSPACE_DIR` names
    /// it, of a member's.
    root: PathBuf,
    /// The `OUT_DIR` the root was inferred from, `None` when `CARGO_WORKSPACE_DIR` names
    /// it. Such a guess still has to be checked with [`Self::is_built_by`].
    guessed_from: Option<PathBuf>,
}

impl ConsumerWorkspace {
    /// Locate the consuming workspace from `CARGO_WORKSPACE_DIR` or `OUT_DIR`.
    ///
    /// Returns `None` when neither locates it, as with `cargo install`, a global
    /// `CARGO_TARGET_DIR` or an external `--target-dir`.
    pub(crate) fn locate() -> Result<Option<Self>, String> {
        let env_override = env::var_os(CARGO_WORKSPACE_DIR_ENV_VAR);
        let out_dir = env::var_os("OUT_DIR").map(PathBuf::from);

        Self::locate_from(env_override.as_deref(), out_dir.as_deref())
    }

    /// Locate the consuming workspace from the values of `CARGO_WORKSPACE_DIR` and
    /// `OUT_DIR`, preferring `CARGO_WORKSPACE_DIR`. Takes them as arguments so tests can
    /// pass their own.
    pub(crate) fn locate_from(
        env_override: Option<&OsStr>,
        out_dir: Option<&Path>,
    ) -> Result<Option<Self>, String> {
        if let Some(root) = Self::explicit_dir(env_override)? {
            return Ok(Some(Self {
                root,
                guessed_from: None,
            }));
        }

        Ok(out_dir.and_then(|out_dir| {
            Some(Self {
                root: Self::root_from_out_dir(out_dir)?,
                guessed_from: Some(out_dir.to_path_buf()),
            })
        }))
    }

    /// Read the consuming workspace's directory from the value of `CARGO_WORKSPACE_DIR`.
    /// Takes the value as an argument so tests can pass their own.
    ///
    /// Returns `None` when it is unset or empty.
    pub(crate) fn explicit_dir(value: Option<&OsStr>) -> Result<Option<PathBuf>, String> {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };

        let root = PathBuf::from(value);

        // A build script runs in its own package's directory, so a relative path
        // resolves against `ros-env`'s sources rather than the consumer's workspace.
        if !root.is_absolute() {
            return Err(format!(
                "`{CARGO_WORKSPACE_DIR_ENV_VAR}` is set to `{}`, which is relative. \
                 Build scripts do not run in the directory you built from, so only an \
                 absolute path is meaningful. In your package or Cargo workspace's \
                 `.cargo/config.toml`, `{{ value = \"\", relative = true }}` has Cargo \
                 expand it for you.",
                root.display()
            ));
        }

        if !root.join("Cargo.toml").is_file() {
            return Err(format!(
                "`{CARGO_WORKSPACE_DIR_ENV_VAR}` is set to `{}`, which does not contain a \
                 Cargo.toml",
                root.display()
            ));
        }

        Ok(Some(root))
    }

    /// Derive a candidate workspace root from Cargo's build-script output directory.
    ///
    /// The walk is bounded strictly to the directory immediately above Cargo's target/build
    /// directory (`<ws>/<target>/<profile>/build` or `<ws>/<target>/<triple>/<profile>/build`),
    /// requiring `<target>` to be named `target` or contain `CACHEDIR.TAG`. This prevents an
    /// external `--target-dir` from walking upward into an unrelated ancestor `Cargo.toml`.
    pub(crate) fn root_from_out_dir(out_dir: &Path) -> Option<PathBuf> {
        if out_dir.file_name() != Some(OsStr::new("out")) {
            return None;
        }

        // `OUT_DIR` sits under a directory named `build` inside Cargo's target/build dir:
        //
        //   <ws>/<target>/<profile>/build/<pkg>-<hash>/out
        //   <ws>/<target>/<triple>/<profile>/build/<pkg>-<hash>/out
        //   <ws>/<target>/<profile>/build/<pkg>/<hash>/out       (build-dir-new-layout)
        //
        // Find the nearest `build` ancestor above `out`, then inspect only the two valid
        // depths above it (3 without `<triple>`, 4 with `<triple>`).
        let build_dir = out_dir
            .ancestors()
            .skip(1)
            .find(|ancestor| ancestor.file_name() == Some(OsStr::new("build")))?;

        for depth in [3, 4] {
            let Some(target_dir) = build_dir.ancestors().nth(depth - 1) else {
                continue;
            };

            let is_cargo_target_dir = target_dir.file_name() == Some(OsStr::new("target"))
                || target_dir.join("CACHEDIR.TAG").is_file();

            if !is_cargo_target_dir {
                continue;
            }

            if let Some(candidate) = build_dir.ancestors().nth(depth) {
                if candidate.join("Cargo.toml").is_file() {
                    return Some(candidate.to_path_buf());
                }
            }
        }

        None
    }

    /// Return the directory `CARGO_WORKSPACE_DIR` names or `OUT_DIR` suggests, the
    /// workspace root or, when named, possibly a member's directory.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Return whether the root was guessed from `OUT_DIR` rather than named by
    /// `CARGO_WORKSPACE_DIR`.
    pub(crate) fn is_guess(&self) -> bool {
        self.guessed_from.is_some()
    }

    /// Return whether `metadata`, read from the workspace, shows it builds into the
    /// `OUT_DIR` its root was guessed from, which confirms the guess. A named root needs no
    /// confirmation.
    pub(crate) fn is_built_by(&self, metadata: &CargoMetadata) -> bool {
        self.guessed_from
            .as_deref()
            .is_none_or(|out_dir| metadata.builds_into(out_dir))
    }

    /// Read the workspace's own manifests, without resolving any dependency.
    ///
    /// This needs neither the network nor a lockfile, and cannot fail on a dependency that
    /// is missing from the local cache.
    pub(crate) fn load_manifests(&self) -> Result<CargoMetadata, String> {
        self.load(MetadataScope::Manifests)
    }

    /// Read the workspace's dependency graph, resolved for the build script's target with
    /// `features`.
    pub(crate) fn load_graph(&self, features: Features) -> Result<CargoMetadata, String> {
        self.load(MetadataScope::Graph(features))
    }

    /// Run `cargo metadata` on the workspace's `Cargo.toml` for `scope` and parse what it
    /// prints.
    fn load(&self, scope: MetadataScope) -> Result<CargoMetadata, String> {
        let manifest_path = self.root.join("Cargo.toml");

        CargoMetadata::parse(&MetadataQuery::new(&manifest_path, scope)?.run()?)
    }
}

/// The features a dependency graph is resolved with.
#[derive(Clone, Copy)]
pub(crate) enum Features {
    /// The default features of each package.
    Default,
    /// Every feature of every package, with `--all-features`.
    All,
}

/// Subset of `cargo metadata --format-version 1` consumed by `ros-env`.
#[derive(Debug, Deserialize)]
pub(crate) struct CargoMetadata {
    /// The members and, without `--no-deps`, every package in the dependency graph.
    pub(crate) packages: Vec<CargoPackage>,
    /// The package ids of the workspace members.
    pub(crate) workspace_members: Vec<String>,
    /// The directory of the workspace's root `Cargo.toml`.
    pub(crate) workspace_root: PathBuf,
    /// The directory the workspace builds into.
    pub(crate) target_directory: PathBuf,
    /// Reported by Cargo versions that support a separate `build.build-dir`.
    #[serde(default)]
    pub(crate) build_directory: Option<PathBuf>,
    /// The workspace's `[workspace.metadata]` table.
    #[serde(default)]
    pub(crate) metadata: Option<serde_json::Value>,
    /// The resolved dependency graph, absent with `--no-deps`.
    #[serde(default)]
    pub(crate) resolve: Option<CargoResolve>,
}

impl CargoMetadata {
    /// Parse the JSON that `cargo metadata --format-version 1` prints.
    fn parse(raw: &str) -> Result<Self, String> {
        serde_json::from_str(raw)
            .map_err(|err| format!("failed to parse `cargo metadata` output: {err}"))
    }

    /// Return the packages of the workspace members, in `workspace_members` order.
    pub(crate) fn members(&self) -> impl Iterator<Item = &CargoPackage> {
        self.workspace_members
            .iter()
            .filter_map(|id| self.packages.iter().find(|pkg| &pkg.id == id))
    }

    /// Return the package id of this `ros-env` crate (`self_manifest_path`) among the
    /// packages, which verifies that the metadata belongs to the build invoking it.
    pub(crate) fn ros_env_package_id(&self, self_manifest_path: &Path) -> Result<String, String> {
        let self_manifest = canonical_or_self(self_manifest_path);

        if let Some(ros_env) = self
            .packages
            .iter()
            .find(|pkg| canonical_or_self(&pkg.manifest_path) == self_manifest)
        {
            return Ok(ros_env.id.clone());
        }

        Err(format!(
            "`{CARGO_WORKSPACE_DIR_ENV_VAR}` resolved to `{}`, whose dependency graph does \
             not depend on this `ros-env` (`{}`).\n\
             Check for a leaked `{CARGO_WORKSPACE_DIR_ENV_VAR}` from another shell (for \
             example from `embuild`), a `[env]` entry missing `force = true`, or a \
             `.cargo/config.toml` picked up from a different working directory.",
            self.workspace_root.display(),
            self_manifest_path.display()
        ))
    }

    /// Return whether `out_dir` lies inside the directory the workspace builds into, which
    /// confirms that a root inferred from `OUT_DIR` is the workspace being built.
    pub(crate) fn builds_into(&self, out_dir: &Path) -> bool {
        let build_dir = self
            .build_directory
            .as_deref()
            .unwrap_or(&self.target_directory);

        canonical_or_self(out_dir).starts_with(canonical_or_self(build_dir))
    }

    /// Return the ids of the packages that the workspace members in `in_scope`, or every
    /// member without it, build and that depend, directly or not, on the package
    /// `package_id`. With `with_tests`, the tests of those members are built too, and so
    /// their dev-dependencies. The members are left out unless another one builds them.
    pub(crate) fn dependents_built_by_members(
        &self,
        package_id: &str,
        in_scope: Option<&HashSet<String>>,
        with_tests: bool,
    ) -> Result<HashSet<&str>, String> {
        let resolve = self
            .resolve
            .as_ref()
            .ok_or("`cargo metadata` output has no `resolve` graph")?;

        // A package missing from the graph has no dependents. Taking the id from the graph
        // lets the result borrow from the graph alone.
        let Some(package_id) = resolve
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .find(|&id| id == package_id)
        else {
            return Ok(HashSet::new());
        };

        let members: Vec<&str> = self
            .workspace_members
            .iter()
            .filter(|id| in_scope.is_none_or(|in_scope| in_scope.contains(*id)))
            .map(String::as_str)
            .collect();

        let tests_built_for: &[&str] = if with_tests { &members } else { &[] };
        let (forward_edges, reverse_edges) = resolve.built_edges(tests_built_for);

        // Walk down from the members and up from the package.
        let built = reachable(&members, &forward_edges);
        let dependents = reachable(&[package_id], &reverse_edges);

        Ok(built.intersection(&dependents).copied().collect())
    }
}

/// A package in the output of `cargo metadata`.
#[derive(Debug, Deserialize)]
pub(crate) struct CargoPackage {
    /// The id Cargo uses for the package in `workspace_members` and in the resolved graph.
    pub(crate) id: String,
    /// The package name, as in its manifest.
    pub(crate) name: String,
    /// The path of the package's `Cargo.toml`.
    pub(crate) manifest_path: PathBuf,
    /// Where the package comes from, `None` for path dependencies and workspace members.
    #[serde(default)]
    pub(crate) source: Option<String>,
    /// The package's `[package.metadata]` table.
    #[serde(default)]
    pub(crate) metadata: Option<serde_json::Value>,
    /// The dependencies the manifest declares, of every kind and for every target.
    #[serde(default)]
    pub(crate) dependencies: Vec<CargoDependency>,
}

impl CargoPackage {
    /// Return whether the package enables `feature` of the dependency `name` in its
    /// `[dev-dependencies]`, so only for its tests, examples and benchmarks.
    pub(crate) fn enables_for_tests(&self, name: &str, feature: &str) -> bool {
        self.dependencies.iter().any(|dep| {
            dep.name == name
                && dep.kind.as_deref() == Some("dev")
                && dep.features.iter().any(|enabled| enabled == feature)
        })
    }
}

/// A dependency as a package's manifest declares it.
#[derive(Debug, Deserialize)]
pub(crate) struct CargoDependency {
    /// The package name, even when the dependency is renamed.
    pub(crate) name: String,
    /// `None` for a normal dependency, else `"dev"` or `"build"`.
    #[serde(default)]
    pub(crate) kind: Option<String>,
    /// The features the manifest enables on the dependency.
    #[serde(default)]
    pub(crate) features: Vec<String>,
}

/// The resolved dependency graph in the output of `cargo metadata`.
#[derive(Debug, Deserialize)]
pub(crate) struct CargoResolve {
    /// One node per package in the graph.
    #[serde(default)]
    pub(crate) nodes: Vec<CargoResolveNode>,
}

impl CargoResolve {
    /// Index the edges that `cargo build` builds, normal and build dependencies, from each
    /// package to its dependencies and back. The dev-dependency edges of the packages in
    /// `tests_built_for`, whose tests are built, are added forward only.
    fn built_edges(&self, tests_built_for: &[&str]) -> (Edges<'_>, Edges<'_>) {
        let mut forward_edges = Edges::new();
        let mut reverse_edges = Edges::new();

        for node in &self.nodes {
            let tests_built = tests_built_for.contains(&node.id.as_str());

            for dep in &node.deps {
                if dep.is_built() {
                    reverse_edges
                        .entry(dep.pkg.as_str())
                        .or_default()
                        .push(node.id.as_str());
                } else if !tests_built {
                    continue;
                }

                forward_edges
                    .entry(node.id.as_str())
                    .or_default()
                    .push(dep.pkg.as_str());
            }
        }

        (forward_edges, reverse_edges)
    }
}

/// A package in the resolved graph, with its dependencies.
#[derive(Debug, Deserialize)]
pub(crate) struct CargoResolveNode {
    /// The package id, matching `CargoPackage::id`.
    pub(crate) id: String,
    /// The package's dependencies of every kind, for the target the graph is filtered to.
    #[serde(default)]
    pub(crate) deps: Vec<CargoNodeDep>,
}

/// An edge of the resolved graph, to one dependency.
#[derive(Debug, Deserialize)]
pub(crate) struct CargoNodeDep {
    /// The package id of the dependency.
    pub(crate) pkg: String,
    /// Each way the package depends on it: as a normal, build or dev-dependency.
    #[serde(default)]
    pub(crate) dep_kinds: Vec<CargoDepKind>,
}

impl CargoNodeDep {
    /// Return whether the edge is built by `cargo build`: a normal or build dependency, not
    /// only a dev-dependency.
    pub(crate) fn is_built(&self) -> bool {
        self.dep_kinds.is_empty()
            || self
                .dep_kinds
                .iter()
                .any(|kind| matches!(kind.kind.as_deref(), None | Some("build")))
    }
}

/// One way a package depends on another.
#[derive(Debug, Deserialize)]
pub(crate) struct CargoDepKind {
    /// `None` for a normal dependency, else `"dev"` or `"build"`.
    #[serde(default)]
    pub(crate) kind: Option<String>,
}

/// Edges of the resolved graph, from a package id to the ids at the other end.
type Edges<'a> = HashMap<&'a str, Vec<&'a str>>;

/// A `cargo metadata` query of the consuming workspace.
///
/// An existing lockfile is never written: `--locked` is always passed when a `Cargo.lock`
/// exists at or above the manifest. The graph includes dev-dependencies and optional
/// dependencies that an outer `cargo build` may not have fetched, so an online retry
/// (still `--locked`) is attempted unless `CARGO_NET_OFFLINE` forbids network access.
struct MetadataQuery<'a> {
    /// The workspace's `Cargo.toml`.
    manifest_path: &'a Path,
    /// The directory of `manifest_path`, where the query runs.
    directory: &'a Path,
    /// What the query reads.
    scope: MetadataScope,
    /// The `cargo` running this build script, or `cargo` from `PATH`.
    cargo: OsString,
    /// The target the build script builds for, which the graph is filtered to.
    target: OsString,
    /// Whether a `Cargo.lock` exists at or above `directory`, which must not be written.
    locked: bool,
    /// Whether the query stays offline: for the manifests only, or when Cargo is offline.
    offline_only: bool,
}

impl<'a> MetadataQuery<'a> {
    /// Prepare a query of `manifest_path` for `scope`, failing when it does not exist.
    fn new(manifest_path: &'a Path, scope: MetadataScope) -> Result<Self, String> {
        if !manifest_path.is_file() {
            return Err(format!("`{}` does not exist", manifest_path.display()));
        }

        let cargo = env::var_os("CARGO").unwrap_or_else(|| OsStr::new("cargo").to_owned());

        let target =
            env::var_os("TARGET").ok_or("Cargo did not provide the build script's TARGET")?;

        let directory = manifest_path
            .parent()
            .expect("Cargo.toml should have a parent directory");

        // Never write an existing lockfile, and stay offline when only manifests are read or
        // Cargo is offline.
        let locked = directory
            .ancestors()
            .any(|directory| directory.join("Cargo.lock").is_file());

        let offline_only = matches!(scope, MetadataScope::Manifests)
            || matches!(
                env::var(CARGO_NET_OFFLINE_ENV_VAR).as_deref(),
                Ok("true") | Ok("1")
            );

        Ok(Self {
            manifest_path,
            directory,
            scope,
            cargo,
            target,
            locked,
            offline_only,
        })
    }

    /// Run the query and return what `cargo metadata` prints. It runs offline first, since
    /// the outer build has usually fetched everything already, then online unless that
    /// cannot help.
    fn run(&self) -> Result<String, String> {
        let offline_error = match self.run_once(true) {
            Ok(stdout) => return Ok(stdout),
            Err(err) => err,
        };

        // If `--locked` already rejected a lockfile mismatch, retrying online with `--locked`
        // cannot succeed and would waste seconds updating the registry index.
        if self.offline_only || offline_error.contains("but --locked was passed") {
            return Err(self.error(&offline_error));
        }

        match self.run_once(false) {
            Ok(stdout) => Ok(stdout),
            Err(online_error) if online_error == offline_error => Err(self.error(&offline_error)),
            Err(online_error) => Err(self.error(&format!(
                "{offline_error}\n(online retry also failed: {online_error})"
            ))),
        }
    }

    /// Run `cargo metadata` once, with `--offline` if `offline`, and return what it prints
    /// or, when it fails, its error output.
    fn run_once(&self, offline: bool) -> Result<String, String> {
        match self.command(offline).output() {
            Ok(output) if output.status.success() => String::from_utf8(output.stdout)
                .map_err(|err| format!("`cargo metadata` produced invalid UTF-8: {err}")),
            Ok(output) => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
            Err(err) => Err(err.to_string()),
        }
    }

    /// Build the `cargo metadata` command, with `--offline` if `offline`.
    fn command(&self, offline: bool) -> Command {
        let mut command = Command::new(&self.cargo);

        command
            .args(["metadata", "--format-version", "1"])
            .arg("--manifest-path")
            .arg(self.manifest_path)
            // Cargo discovers `.cargo/config.toml` from cwd, not from --manifest-path.
            .current_dir(self.directory);

        match self.scope {
            MetadataScope::Manifests => {
                command.arg("--no-deps");
            }
            MetadataScope::Graph(features) => {
                command.arg("--filter-platform").arg(&self.target);

                if matches!(features, Features::All) {
                    command.arg("--all-features");
                }
            }
        }

        if offline {
            command.arg("--offline");
        }

        if self.locked {
            command.arg("--locked");
        }

        command
    }

    /// Explain why the query failed, given the error output of `cargo metadata`.
    fn error(&self, cargo_error: &str) -> String {
        let manifest_path = self.manifest_path.display();

        if matches!(self.scope, MetadataScope::Manifests) {
            return format!("failed to read the manifests of {manifest_path}:\n{cargo_error}");
        }

        // Only the online retry downloads a dependency missing from the local cache.
        let offline_note = if self.offline_only {
            format!(" `{CARGO_NET_OFFLINE_ENV_VAR}` is set, so `ros-env` did not download it.")
        } else {
            String::new()
        };

        format!(
            "failed to read the dependency graph of {manifest_path}:\n{cargo_error}\n\
             This query runs with that directory as its working directory, so a \
             `.cargo/config.toml` further down, a `[patch]` table for instance, is not in \
             effect and can make the lockfile look out of date. Point \
             `{CARGO_WORKSPACE_DIR_ENV_VAR}` at the directory whose configuration the build \
             uses. If instead a dependency (such as a dev-dependency) is missing from the \
             local cache, `cargo fetch` adds it.{offline_note}"
        )
    }
}

/// What a `cargo metadata` query reads.
#[derive(Clone, Copy)]
enum MetadataScope {
    /// Only the workspace's own manifests, with `--no-deps`.
    Manifests,
    /// The dependency graph, resolved for the build script's target with these features.
    Graph(Features),
}

/// Canonicalize `path` so that paths through symlinks or `..` compare equal, keeping it
/// as it is when that fails, for instance because it does not exist.
pub(crate) fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Every node reachable from `roots` through `edges`, `roots` excluded.
fn reachable<'a>(roots: &[&'a str], edges: &Edges<'a>) -> HashSet<&'a str> {
    let mut visited = HashSet::new();
    let mut queue: VecDeque<&'a str> = roots.iter().copied().collect();

    while let Some(id) = queue.pop_front() {
        for &next in edges.get(id).into_iter().flatten() {
            if visited.insert(next) {
                queue.push_back(next);
            }
        }
    }

    visited
}
