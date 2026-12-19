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
    cargo::{output_path, rerun_if_environment_changed, warning},
    codegen::{render_interfaces, write_if_changed},
    interfaces::{EnvironmentRequests, InterfaceRegistry, ROS_ENV_INTERFACES_ENV_VAR},
};

/// Stop the build with a diagnostic owned by `ros-env`.
fn fail(message: impl Display) -> ! {
    eprintln!("ros-env: {message}");
    std::process::exit(1);
}

/// Generate `$OUT_DIR/interfaces.rs` with a module for each interface package that
/// `ROS_ENV_INTERFACES` names, or for every generated interface package on
/// `AMENT_PREFIX_PATH` when it is unset.
fn main() {
    // `src/shim.rs` provides the packages instead, so there is nothing to do.
    if env::var_os("CARGO_FEATURE_USE_ROS_SHIM").is_some() {
        return;
    }

    rerun_if_environment_changed(AMENT_PREFIX_PATH_ENV_VAR);
    rerun_if_environment_changed(ROS_ENV_INTERFACES_ENV_VAR);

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

    // `ROS_ENV_INTERFACES` selects the packages, and without it every package is included.
    let (selection, warnings) = match environment_requests {
        Some(requests) => requests.select(&registry).unwrap_or_else(|err| fail(err)),
        None => registry.include_everything(),
    };

    for message in warnings {
        warning(message);
    }

    // Watch the selected sources and write the module of each package.
    selection.rerun_if_sources_change();

    let source = render_interfaces(&selection).unwrap_or_else(|err| fail(err));
    write_if_changed(&out_file, &source).unwrap_or_else(|err| fail(err));
}
