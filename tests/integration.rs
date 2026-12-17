//! Builds throwaway crates that depend on ros-env against mock ROS prefixes.

// Each test binary uses only some of the shared helpers.
#[allow(dead_code)]
mod common;

use common::{
    TempDir, assert_success, cargo_cmd, ros_env_dir, write_file, write_generated_manifest,
};
use std::path::Path;
use std::process::Output;

/// Install a crate for `package` under `prefix` the way `rosidl_generator_rs` does,
/// with one `msg` kind made of `msg_body` and `rmw_body`. `include_marker` adds
/// `[package.metadata.ros-env] include = true`, and `star_deps` become `*` dependencies.
fn create_mock_interface_crate(
    prefix: &Path,
    package: &str,
    include_marker: bool,
    star_deps: &[&str],
    msg_body: &str,
    rmw_body: &str,
) {
    write_generated_manifest(prefix, package, include_marker, star_deps);

    let rust_dir = prefix.join("share").join(package).join("rust");
    write_file(&rust_dir.join("src/lib.rs"), "// standalone\n");
    write_file(&rust_dir.join("src/msg.rs"), msg_body);
    write_file(&rust_dir.join("src/msg/rmw.rs"), rmw_body);
}

/// Join `prefixes` into an `AMENT_PREFIX_PATH` value.
fn join_prefixes(prefixes: &[&Path]) -> std::ffi::OsString {
    std::env::join_paths(prefixes).expect("join AMENT_PREFIX_PATH")
}

/// Panic unless the command failed with `needle` in its stderr.
fn assert_failure_contains(output: &Output, needle: &str, context: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !output.status.success(),
        "{context} unexpectedly succeeded!\nstderr:\n{stderr}"
    );

    assert!(
        stderr.contains(needle),
        "{context} failed without expected text `{needle}`!\nstderr:\n{stderr}"
    );
}

/// A crate depending on ros-env by path, with `lib_rs` as its library source.
fn write_app(app: &Path, lib_rs: &str) {
    write_file(
        &app.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {:?} }}\n",
            ros_env_dir()
        ),
    );

    write_file(&app.join("src/lib.rs"), lib_rs);
}

#[test]
fn edition_2021_compiles_bare_extern_c_and_transitive_deps_with_overlay() {
    let tmp = TempDir::new("ed2021-overlay");
    let overlay = tmp.path().join("overlay");
    let underlay = tmp.path().join("underlay");
    let app = tmp.path().join("app");

    // Overlay std_msgs has bare `extern "C"` (rejected by Rust 2024!) across msg, srv,
    // and action, and depends on builtin_interfaces.
    create_mock_interface_crate(
        &overlay,
        "std_msgs",
        true,
        &["builtin_interfaces"],
        "pub struct Header { pub stamp: builtin_interfaces::msg::Time, pub from_overlay: bool }\n",
        "extern \"C\" { #[allow(dead_code)] fn mock_std_msgs_init(); }\npub struct Header { pub stamp: builtin_interfaces::msg::rmw::Time }\n",
    );
    write_file(
        &overlay.join("share/std_msgs/rust/src/srv.rs"),
        "extern \"C\" { #[allow(dead_code)] fn mock_srv_ts(); }\npub struct Ping;\n",
    );
    write_file(
        &overlay.join("share/std_msgs/rust/src/srv/rmw.rs"),
        "extern \"C\" { #[allow(dead_code)] fn mock_srv_rmw_ts(); }\npub struct Ping;\n",
    );
    write_file(
        &overlay.join("share/std_msgs/rust/src/action.rs"),
        "extern \"C\" { #[allow(dead_code)] fn mock_action_ts(); }\npub struct Spin;\n",
    );
    write_file(
        &overlay.join("share/std_msgs/rust/src/action/rmw.rs"),
        "extern \"C\" { #[allow(dead_code)] fn mock_action_rmw_ts(); }\npub struct Spin;\n",
    );
    // Underlay std_msgs has a different field so we prove overlay won.
    create_mock_interface_crate(
        &underlay,
        "std_msgs",
        true,
        &[],
        "pub struct Header { pub from_underlay: bool }\n",
        "pub struct Header;\n",
    );
    // Not marked, so only included because std_msgs depends on it.
    create_mock_interface_crate(
        &underlay,
        "builtin_interfaces",
        false,
        &[],
        "pub struct Time { pub sec: i32 }\n",
        "pub struct Time { pub sec: i32 }\n",
    );
    // A manifest that cannot be parsed is left out with a warning instead of being
    // dropped silently, and does not break the build.
    write_file(
        &underlay.join("share/broken_msgs/rust/Cargo.toml"),
        "[package\nname = ",
    );

    write_app(
        &app,
        "pub fn header() -> ros_env::std_msgs::msg::Header {\n\
             let _ = ros_env::std_msgs::srv::Ping;\n\
             let _ = ros_env::std_msgs::action::Spin;\n\
             ros_env::std_msgs::msg::Header {\n\
                 stamp: ros_env::builtin_interfaces::msg::Time { sec: 42 },\n\
                 from_overlay: true,\n\
             }\n\
         }\n",
    );

    let prefixes = join_prefixes(&[&overlay, &underlay]);
    let out = cargo_cmd(&app, &["check"], &[("AMENT_PREFIX_PATH", &prefixes)]);
    assert_success(&out, "cargo check with bare extern C + overlay");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("left out `broken_msgs`, failed to parse generated manifest"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn ros_env_interfaces_selects_only_named_packages_and_their_dependencies() {
    let tmp = TempDir::new("env-var");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");

    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &["builtin_interfaces"],
        "pub struct Int32 { pub data: i32, pub stamp: builtin_interfaces::msg::Time }\n",
        "pub struct Int32 { pub data: i32 }\n",
    );
    create_mock_interface_crate(
        &prefix,
        "builtin_interfaces",
        true,
        &[],
        "pub struct Time { pub sec: i32 }\n",
        "pub struct Time { pub sec: i32 }\n",
    );
    // Would break the build if it were included.
    create_mock_interface_crate(
        &prefix,
        "broken_msgs",
        true,
        &[],
        "THIS IS INVALID RUST SYNTAX {{{{",
        "",
    );

    write_app(
        &app,
        "pub fn v() -> ros_env::std_msgs::msg::Int32 {\n\
             ros_env::std_msgs::msg::Int32 {\n\
                 data: 7,\n\
                 stamp: ros_env::builtin_interfaces::msg::Time { sec: 1 },\n\
             }\n\
         }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);
    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("ROS_ENV_INTERFACES", std::ffi::OsStr::new("std_msgs")),
        ],
    );
    assert_success(&out, "ROS_ENV_INTERFACES explicit list");

    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            (
                "ROS_ENV_INTERFACES",
                std::ffi::OsStr::new("std_msgs nav_msgs"),
            ),
        ],
    );
    assert_failure_contains(
        &out,
        "`nav_msgs`, requested by ROS_ENV_INTERFACES",
        "ROS_ENV_INTERFACES naming a missing package",
    );
}

#[test]
fn ros_env_interfaces_rejects_non_generated_ament_cargo_package() {
    let tmp = TempDir::new("non-generated");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");

    // Installed at share/rclrs/rust/Cargo.toml without `include = true`
    create_mock_interface_crate(&prefix, "rclrs", false, &[], "pub struct Node;\n", "");
    write_app(&app, "");

    let prefixes = join_prefixes(&[&prefix]);
    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("ROS_ENV_INTERFACES", std::ffi::OsStr::new("rclrs")),
        ],
    );
    assert_failure_contains(&out, "include = true", "requesting non-generated crate");
}
