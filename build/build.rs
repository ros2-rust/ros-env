//! Build script of `ros-env`. It finds the Rust crates that `rosidl_generator_rs`
//! installs on `AMENT_PREFIX_PATH` and generates the `interfaces.rs` that `src/lib.rs`
//! includes.

mod cargo;
mod codegen;
mod interfaces;

use ament_rs::AMENT_PREFIX_PATH_ENV_VAR;
use std::env;
use std::fmt::Display;

use crate::{
    cargo::{
        CARGO_NET_OFFLINE_ENV_VAR, CARGO_WORKSPACE_DIR_ENV_VAR, output_path,
        rerun_if_environment_changed, warning,
    },
    codegen::{render_interfaces, write_if_changed},
    interfaces::{
        EnvironmentRequests, Fallback, InterfaceRegistry, InterfaceSelection,
        ROS_ENV_INTERFACES_ENV_VAR, ROS_ENV_PACKAGES_ENV_VAR, SelectionError, WorkspaceRequests,
        WorkspaceScope,
    },
};

/// Stop the build with a diagnostic owned by `ros-env`.
fn fail(message: impl Display) -> ! {
    eprintln!("ros-env: {message}");
    std::process::exit(1);
}

/// Generate `$OUT_DIR/interfaces.rs` with a module for each interface package that
/// `ROS_ENV_INTERFACES` names or, when it is unset, that `select_from_workspace` picks.
fn main() {
    // `src/shim.rs` provides the packages instead, so there is nothing to do.
    if env::var_os("CARGO_FEATURE_USE_ROS_SHIM").is_some() {
        return;
    }

    rerun_if_environment_changed(AMENT_PREFIX_PATH_ENV_VAR);
    rerun_if_environment_changed(ROS_ENV_INTERFACES_ENV_VAR);
    rerun_if_environment_changed(ROS_ENV_PACKAGES_ENV_VAR);
    rerun_if_environment_changed(CARGO_WORKSPACE_DIR_ENV_VAR);
    rerun_if_environment_changed(CARGO_NET_OFFLINE_ENV_VAR);

    let out_file = output_path("interfaces.rs");

    let environment_requests =
        EnvironmentRequests::from_env().map(|requests| requests.unwrap_or_else(|err| fail(err)));

    // Index the crates installed under each prefix on `AMENT_PREFIX_PATH`, overlays first.
    // If the variable is unset, there is nothing to select.
    let Some(registry) = InterfaceRegistry::discover() else {
        if environment_requests.is_some() {
            fail(format_args!(
                "`{ROS_ENV_INTERFACES_ENV_VAR}` is set, but {AMENT_PREFIX_PATH_ENV_VAR} is \
                 not, so there are no interface packages to select from. Source the ROS 2 \
                 installation, and make sure your build system passes \
                 {AMENT_PREFIX_PATH_ENV_VAR} through to this build script."
            ));
        }

        warning(format_args!(
            "{AMENT_PREFIX_PATH_ENV_VAR} is not set, ros_env will be empty"
        ));

        write_if_changed(&out_file, "").unwrap_or_else(|err| fail(err));
        return;
    };

    // `ROS_ENV_INTERFACES` takes precedence over what the workspace declares.
    let (selection, warnings) = match environment_requests {
        Some(requests) => requests.select(&registry).unwrap_or_else(|err| fail(err)),
        None => select_from_workspace(&registry),
    };

    for message in warnings {
        warning(message);
    }

    // Watch the selected sources and write the module of each package.
    selection.rerun_if_sources_change();

    let source = render_interfaces(&selection).unwrap_or_else(|err| fail(err));
    write_if_changed(&out_file, &source).unwrap_or_else(|err| fail(err));
}

/// Select the interfaces the consuming workspace and its dependencies declare, or
/// everything when the workspace itself does not declare any or cannot be found or read.
/// Returns the selection and the warnings left to show.
///
/// The workspace is the one in `CARGO_WORKSPACE_DIR`, or else the one whose target
/// directory holds `OUT_DIR`.
///
/// Selection is opt-in: only a workspace that declares interfaces itself, in
/// `[workspace.metadata.ros-env]` or in a member's `[package.metadata.ros-env]`, gets it.
/// What dependencies declare only counts once it does.
/// Telling whether it does needs only `cargo metadata --no-deps`, which cannot fail on
/// the network or the lockfile, so a workspace that did not opt in never sees an error
/// from here.
fn select_from_workspace(registry: &InterfaceRegistry) -> (InterfaceSelection, Vec<String>) {
    let packages =
        WorkspaceScope::packages_from_env().map(|scope| scope.unwrap_or_else(|err| fail(err)));

    // With `ROS_ENV_PACKAGES` set, failing to locate the workspace is an error instead of a
    // reason to include everything.
    let scoped_by_packages = packages.is_some();

    // Cargo enables the feature for builds of tests when it is set in `[dev-dependencies]`.
    let include_dev_interfaces = env::var_os("CARGO_FEATURE_DEV_INTERFACES").is_some();

    let fallback = match WorkspaceRequests::load(packages, include_dev_interfaces) {
        Ok((requests, warnings)) => {
            // Shown before resolving, which can fail the build.
            for message in warnings {
                warning(message);
            }

            return requests.select(registry).unwrap_or_else(|err| fail(err));
        }
        Err(SelectionError::Fatal(err)) => fail(err),
        Err(SelectionError::Fallback(Fallback::Unlocated)) if scoped_by_packages => {
            fail(format_args!(
                "`{ROS_ENV_PACKAGES_ENV_VAR}` is set, but `ros-env` could not locate the \
                 consuming Cargo workspace from OUT_DIR. Set `{CARGO_WORKSPACE_DIR_ENV_VAR}` \
                 as well."
            ))
        }
        Err(SelectionError::Fallback(fallback)) => fallback,
    };

    let (selection, excluded) = registry.include_everything();
    let warnings = fallback.warning().into_iter().chain(excluded).collect();

    (selection, warnings)
}
