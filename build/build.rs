//! Build script of `ros-env`. It finds the Rust crates that `rosidl_generator_rs`
//! installs on `AMENT_PREFIX_PATH` and generates the `interfaces.rs` that `src/lib.rs`
//! includes.

mod codegen;
mod interfaces;

use ament_rs::{AMENT_PREFIX_PATH_ENV_VAR, search_paths::get_search_paths};
use cargo_toml::Manifest;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::{env, fs};

use crate::codegen::{render_interfaces, write_if_changed};
use crate::interfaces::{InterfaceSelection, SelectedInterface};

/// Stop the build with a diagnostic owned by `ros-env`.
fn fail(message: impl Display) -> ! {
    eprintln!("ros-env: {message}");
    std::process::exit(1);
}

/// Return whether the manifest at `path` marks a generated crate with
/// `[package.metadata.ros-env] include = true`. An unreadable manifest is not marked.
fn is_marked_for_inclusion(path: &PathBuf) -> bool {
    Manifest::from_path(path)
        .map(|manifest| {
            manifest
                .package
                .as_ref()
                .and_then(|pkg| pkg.metadata.as_ref())
                .and_then(|metadata| metadata.get("ros-env"))
                .and_then(|ros_env| ros_env.get("include"))
                .and_then(|include| include.as_bool())
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// Return the names of the dependencies with a `*` version requirement. They are
/// assumed to be other exported interface packages, whose modules the crate's code
/// refers to.
fn star_dep_names(manifest: &Manifest) -> Vec<String> {
    manifest
        .dependencies
        .iter()
        .filter(|(_, version)| version.req() == "*")
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// Return the package name of an installed crate from its directory,
/// `<prefix>/share/<package>/rust`.
fn crate_name_from_ament_package_dir(package_dir: &Path) -> &str {
    package_dir
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .expect("AMENT package directory should be <prefix>/share/<package>/rust")
}

/// Generate `$OUT_DIR/interfaces.rs` with a module for every generated interface
/// package on `AMENT_PREFIX_PATH`.
fn main() {
    // `src/shim.rs` provides the packages instead, so there is nothing to do.
    if env::var_os("CARGO_FEATURE_USE_ROS_SHIM").is_some() {
        return;
    }

    println!("cargo:rerun-if-env-changed={AMENT_PREFIX_PATH_ENV_VAR}");

    let ament_prefix_paths = get_search_paths().unwrap_or_default();

    // Re-export any generated interface crates that we find. AMENT_PREFIX_PATH
    // can contain overlays and underlays that provide the same package, so keep
    // the first provider according to the search path order.
    let mut discovered_packages = HashSet::new();
    let export_candidates: Vec<PathBuf> = ament_prefix_paths
        .iter()
        .map(PathBuf::from)
        .flat_map(|base_path| {
            // 1. Try to read share/ directory
            fs::read_dir(base_path.join("share")).into_iter().flatten()
        })
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .flat_map(|package_dir| {
            // 2. Try to read <package>/rust/ directory
            fs::read_dir(package_dir.path().join("rust"))
                .into_iter()
                .flatten()
        })
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.file_name() == Some(std::ffi::OsStr::new("Cargo.toml")))
        .filter(|path| {
            path.parent()
                .map(crate_name_from_ament_package_dir)
                .map(|package| discovered_packages.insert(package.to_owned()))
                .unwrap_or(false)
        })
        .collect();

    let candidate_by_package: HashMap<String, PathBuf> = export_candidates
        .iter()
        .filter_map(|path| {
            path.parent()
                .map(crate_name_from_ament_package_dir)
                .map(|package| (package.to_owned(), path.to_owned()))
        })
        .collect();

    let dependencies_by_package: HashMap<String, Vec<String>> = candidate_by_package
        .iter()
        .filter_map(|(package, cargo_toml)| {
            Manifest::from_path(cargo_toml)
                .ok()
                .map(|manifest| (package.to_owned(), star_dep_names(&manifest)))
        })
        .collect();

    // Include dependencies of exported packages too. Some distro packages export
    // generated crates whose metadata is incomplete, but their generated Rust code
    // still imports dependency packages through the ros-env crate root.
    let mut included_packages: HashSet<String> = export_candidates
        .iter()
        .filter(|path| is_marked_for_inclusion(path))
        .filter_map(|path| {
            path.parent()
                .map(crate_name_from_ament_package_dir)
                .map(str::to_owned)
        })
        .collect();
    let mut pending_packages: VecDeque<String> = included_packages.iter().cloned().collect();

    while let Some(package) = pending_packages.pop_front() {
        let Some(dependencies) = dependencies_by_package.get(&package) else {
            continue;
        };

        for dependency in dependencies {
            if candidate_by_package.contains_key(dependency)
                && included_packages.insert(dependency.clone())
            {
                pending_packages.push_back(dependency.clone());
            }
        }
    }

    loop {
        let invalid_packages: Vec<String> = included_packages
            .iter()
            .filter(|package| {
                dependencies_by_package
                    .get(*package)
                    .map(|dependencies| {
                        dependencies
                            .iter()
                            .any(|dependency| !included_packages.contains(dependency))
                    })
                    .unwrap_or(false)
            })
            .cloned()
            .collect();

        if invalid_packages.is_empty() {
            break;
        }

        for package in invalid_packages {
            included_packages.remove(&package);
        }
    }

    let export_crate_tomls: Vec<PathBuf> = export_candidates
        .into_iter()
        .filter(|path| {
            path.parent()
                .map(crate_name_from_ament_package_dir)
                .map(|package| included_packages.contains(package))
                .unwrap_or(false)
        })
        .collect();

    // Make sure the script re-runs if any of the sources we want to include change.
    for cargo_toml in &export_crate_tomls {
        println!("cargo:rerun-if-changed={}", cargo_toml.display());

        if let Some(package_dir) = cargo_toml.parent() {
            let src_dir = package_dir.join("src");
            println!("cargo:rerun-if-changed={}", src_dir.display());
        }
    }

    let packages = export_crate_tomls
        .into_iter()
        .filter_map(|cargo_toml| {
            let rust_dir = cargo_toml.parent()?.to_path_buf();
            let name = crate_name_from_ament_package_dir(&rust_dir).to_owned();
            let mut dependencies = dependencies_by_package
                .get(&name)
                .cloned()
                .unwrap_or_default();
            dependencies.sort();
            dependencies.dedup();
            Some(SelectedInterface {
                name,
                rust_dir,
                dependencies,
            })
        })
        .collect();

    let source =
        render_interfaces(&InterfaceSelection::new(packages)).unwrap_or_else(|err| fail(err));
    let out_path =
        PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set")).join("interfaces.rs");
    write_if_changed(&out_path, &source).unwrap_or_else(|err| fail(err));
}
