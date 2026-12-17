//! End-to-end test against a real sourced ROS 2 installation with pre-generated
//! Rust interface crates (`example_interfaces` and `test_msgs`, e.g. from
//! `ros-lyrical-example-interfaces` and `ros-lyrical-test-msgs`, which pull in
//! `rosidl_generator_rs`).
//!
//! Marked `#[ignore]` so a plain `cargo test` does not depend on what else is installed.
//! The test builds a separate project from scratch, once with every generated interface
//! package on `AMENT_PREFIX_PATH`. That is slow with a large workspace sourced and fails if
//! any of those packages does not compile. It also fetches `rosidl_runtime_rs` from
//! crates.io. Run it inside a sourced ROS 2 environment with:
//!
//!     cargo test --locked --test ros_e2e -- --ignored

// Each test binary uses only some of the shared helpers.
#[allow(dead_code)]
mod common;

use common::{
    TempDir, assert_packages, assert_success, cargo_cmd, generated_interfaces, package_modules,
    ros_env_dir, write_file,
};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;

#[test]
#[ignore = "builds every installed interface package from scratch, see the module docs"]
fn compiles_links_and_runs_real_generated_msg_srv_action_selected_and_everything() {
    let ament_prefix_path = std::env::var_os("AMENT_PREFIX_PATH")
        .expect("AMENT_PREFIX_PATH must be set (source /opt/ros/<distro>/setup.bash)");
    let ros_distro = std::env::var_os("ROS_DISTRO")
        .expect("ROS_DISTRO must be set (source /opt/ros/<distro>/setup.bash)");

    let tmp = TempDir::new("real-ros");
    let app = tmp.path().join("app");
    let ros_env = ros_env_dir();

    // The consumer project, from `tests/fixtures/ros_e2e_consumer`.
    let manifest = with_ros_env_path(
        include_str!("fixtures/ros_e2e_consumer/Cargo.toml.in"),
        &ros_env,
    );

    write_file(&app.join("Cargo.toml"), &manifest);

    write_file(
        &app.join("src/main.rs"),
        include_str!("fixtures/ros_e2e_consumer/src/main.rs"),
    );

    // Every build gets the sourced ROS 2 environment, which `cargo_cmd` clears otherwise.
    let sourced = [
        ("AMENT_PREFIX_PATH", ament_prefix_path.as_os_str()),
        ("ROS_DISTRO", ros_distro.as_os_str()),
    ];

    // 1. `cargo run` with only `example_interfaces` selected: compiles edition 2021 bare
    //    `extern "C"` blocks, links real C typesupport & generator libraries, and runs
    //    FFI calls cleanly.
    let selected = [
        sourced[0],
        sourced[1],
        ("ROS_ENV_INTERFACES", OsStr::new("example_interfaces")),
    ];
    let run_out = cargo_cmd(&app, &["run"], &selected);
    assert_success(&run_out, "cargo run against real ROS 2 generated crates");

    // `example_interfaces` and the packages it depends on are in, and other installed
    // packages such as `test_msgs` are left out.
    let generated = generated_interfaces(&app.join("target"));
    assert_packages(
        &generated,
        &["example_interfaces", "action_msgs", "builtin_interfaces"],
        &["test_msgs", "rcl_interfaces"],
    );

    // 2. `cargo test` without `ROS_ENV_INTERFACES`: includes every generated package
    //    installed, compiles them all, and runs real FFI against `test_msgs`.
    let test_out = cargo_cmd(&app, &["test"], &sourced);
    assert_success(
        &test_out,
        "cargo test including every installed package against real ROS 2",
    );

    // Every package with a generated crate on `AMENT_PREFIX_PATH` is in, not only the
    // ones the consumer uses.
    let generated = generated_interfaces(&app.join("target"));
    assert_eq!(
        package_modules(&generated),
        installed_interface_packages(&ament_prefix_path),
        "cargo test should include every installed interface package"
    );

    // 3. Declaring interfaces in `Cargo.toml`: `cargo build` includes only what is
    //    declared, and `cargo test` adds the `dev-interfaces` the tests use.
    let declarations = with_ros_env_path(
        include_str!("fixtures/ros_e2e_consumer/declarations.toml.in"),
        &ros_env,
    );

    write_file(
        &app.join("Cargo.toml"),
        &format!("{manifest}\n{declarations}"),
    );

    let run_declared = |command: &str| cargo_cmd(&app, &[command], &sourced);
    assert_success(&run_declared("build"), "cargo build declaring interfaces");

    let generated = generated_interfaces(&app.join("target"));
    assert_packages(&generated, &["example_interfaces"], &["test_msgs"]);

    assert_success(
        &run_declared("test"),
        "cargo test with dev-interfaces against real ROS 2",
    );
}

/// `template`, a file of the consumer fixture, with `@ROS_ENV@` replaced by the path to
/// this crate.
fn with_ros_env_path(template: &str, ros_env: &Path) -> String {
    template.replace("@ROS_ENV@", &ros_env.display().to_string())
}

/// The packages with a generated crate, `<prefix>/share/<package>/rust/Cargo.toml`, in any
/// prefix of `ament_prefix_path`.
fn installed_interface_packages(ament_prefix_path: &OsStr) -> BTreeSet<String> {
    let mut packages = BTreeSet::new();

    for prefix in std::env::split_paths(ament_prefix_path) {
        let Ok(entries) = fs::read_dir(prefix.join("share")) else {
            continue;
        };

        for entry in entries.flatten() {
            if entry.path().join("rust/Cargo.toml").is_file() {
                packages.insert(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }

    packages
}
