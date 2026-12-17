//! Helpers shared by the test binaries. Each binary compiles this module on its own.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

/// Keeps the directories of tests running in parallel in one process apart.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh directory under the system temp directory, removed on drop.
pub(crate) struct TempDir {
    /// Removed with everything in it when the `TempDir` drops.
    path: PathBuf,
}

impl TempDir {
    /// Create an empty directory named after `label`, the process id and a counter.
    pub(crate) fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);

        let path =
            std::env::temp_dir().join(format!("ros-env-test-{label}-{}-{id}", std::process::id()));

        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");

        Self { path }
    }

    /// Return the directory, which exists until `self` drops.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// The directory of this `ros-env`, for test crates to depend on by path.
pub(crate) fn ros_env_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Write `content` to `path`, creating its parent directories first.
pub(crate) fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }

    fs::write(path, content).expect("write file");
}

/// Write the `Cargo.toml` that `rosidl_generator_rs` installs for a generated crate.
pub(crate) fn write_generated_manifest(
    prefix: &Path,
    package: &str,
    include_marker: bool,
    star_deps: &[&str],
) {
    let mut toml = format!(
        "[package]\nname = \"{package}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nrosidl_runtime_rs = \"0.7\"\n"
    );

    for dep in star_deps {
        toml.push_str(&format!("{dep} = \"*\"\n"));
    }

    if include_marker {
        toml.push_str("\n[package.metadata.ros-env]\ninclude = true\n");
    }

    write_file(
        &prefix.join("share").join(package).join("rust/Cargo.toml"),
        &toml,
    );
}

/// Run `cargo` with `args` in `cwd` and wait for it. Variables from the developer's
/// shell that would change the result are cleared first, then `envs` are set.
pub(crate) fn cargo_cmd(cwd: &Path, args: &[&str], envs: &[(&str, &std::ffi::OsStr)]) -> Output {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);

    cmd.args(args)
        .current_dir(cwd)
        // Clear env vars that might be inherited from the developer's shell
        .env_remove("AMENT_PREFIX_PATH")
        .env_remove("ROS_ENV_INTERFACES")
        .env_remove("ROS_ENV_PACKAGES")
        .env_remove("CARGO_WORKSPACE_DIR")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        // Plain output, so tests can search it even when the caller forces colors.
        .env("CARGO_TERM_COLOR", "never")
        .env("ROS_DISTRO", "jazzy");

    for (k, v) in envs {
        cmd.env(k, v);
    }

    cmd.output().expect("spawn cargo")
}

/// Panic unless the command succeeded, showing its stdout and stderr under `context`.
pub(crate) fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed!\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The `interfaces.rs` of the `ros-env` build in the debug profile of `target`. Panics
/// unless there is exactly one.
pub(crate) fn generated_interfaces(target: &Path) -> String {
    // A missing `debug/build` means nothing was built, which the count below reports.
    let entries = fs::read_dir(target.join("debug/build"))
        .into_iter()
        .flatten();

    let mut generated = Vec::new();

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();

        // Older Cargo builds into `build/ros-env-<hash>/out`, newer Cargo with its build-dir
        // layout into `build/ros-env/<hash>/out`.
        let out_dirs: Vec<PathBuf> = if name.starts_with("ros-env-") {
            vec![entry.path().join("out")]
        } else if name == "ros-env" {
            fs::read_dir(entry.path())
                .into_iter()
                .flatten()
                .flatten()
                .map(|hash| hash.path().join("out"))
                .collect()
        } else {
            Vec::new()
        };

        for path in out_dirs.iter().map(|out| out.join("interfaces.rs")) {
            if path.is_file() {
                generated.push(fs::read_to_string(path).expect("read interfaces.rs"));
            }
        }
    }

    assert_eq!(
        generated.len(),
        1,
        "expected exactly 1 ros-env build under {}",
        target.display()
    );

    generated.remove(0)
}

/// The package modules of a generated `interfaces.rs`, its top-level `pub mod <package> {`
/// lines.
pub(crate) fn package_modules(generated: &str) -> BTreeSet<String> {
    generated
        .lines()
        .filter_map(|line| line.strip_prefix("pub mod ")?.strip_suffix(" {"))
        .map(str::to_owned)
        .collect()
}

/// Assert that a generated `interfaces.rs` has a module for each package in `included` and
/// none for those in `left_out`.
pub(crate) fn assert_packages(generated: &str, included: &[&str], left_out: &[&str]) {
    let modules = package_modules(generated);

    for package in included {
        assert!(
            modules.contains(*package),
            "`{package}` is missing from {modules:?}"
        );
    }

    for package in left_out {
        assert!(
            !modules.contains(*package),
            "`{package}` should be left out of {modules:?}"
        );
    }
}
