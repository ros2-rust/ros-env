//! Helpers for the build script's side of Cargo: `cargo::` instructions and `OUT_DIR`.

use std::env;
use std::fmt::Display;
use std::path::{Path, PathBuf};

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
