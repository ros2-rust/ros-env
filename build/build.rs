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
    interfaces::InterfaceRegistry,
};

/// Stop the build with a diagnostic owned by `ros-env`.
fn fail(message: impl Display) -> ! {
    eprintln!("ros-env: {message}");
    std::process::exit(1);
}

/// Generate `$OUT_DIR/interfaces.rs` with a module for every generated interface
/// package on `AMENT_PREFIX_PATH`.
fn main() {
    // `src/shim.rs` provides the packages instead, so there is nothing to do.
    if env::var_os("CARGO_FEATURE_USE_ROS_SHIM").is_some() {
        return;
    }

    rerun_if_environment_changed(AMENT_PREFIX_PATH_ENV_VAR);

    let out_file = output_path("interfaces.rs");

    // Index the crates installed under each prefix on `AMENT_PREFIX_PATH`, overlays first.
    // If the variable is unset, there is nothing to select.
    let Some(registry) = InterfaceRegistry::discover() else {
        warning(format_args!(
            "{AMENT_PREFIX_PATH_ENV_VAR} is not set, ros_env will be empty"
        ));

        write_if_changed(&out_file, "").unwrap_or_else(|err| fail(err));
        return;
    };

    // Select every generated crate that can be included with all its dependencies, and
    // warn about each one left out and why.
    let (selection, excluded) = registry.everything();

    for reason in excluded {
        warning(format_args!("left out {reason}"));
    }

    // Watch the selected sources and write the module of each package.
    selection.rerun_if_sources_change();

    let source = render_interfaces(&selection).unwrap_or_else(|err| fail(err));
    write_if_changed(&out_file, &source).unwrap_or_else(|err| fail(err));
}
