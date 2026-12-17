//! Builds throwaway crates that depend on ros-env against mock ROS prefixes.

// Each test binary uses only some of the shared helpers.
#[allow(dead_code)]
mod common;

use common::{
    TempDir, assert_packages, assert_success, cargo_cmd, generated_interfaces, ros_env_dir,
    write_file, write_generated_manifest,
};
use std::fs;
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
    write_declaring_app(app, "app", &[], lib_rs);
}

/// A crate named `name` depending on ros-env by path that declares `interfaces`.
fn write_declaring_app(app: &Path, name: &str, interfaces: &[&str], lib_rs: &str) {
    let mut manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nros-env = {{ path = {:?} }}\n",
        ros_env_dir()
    );

    if !interfaces.is_empty() {
        manifest.push_str(&format!(
            "\n[package.metadata.ros-env]\ninterfaces = {interfaces:?}\n"
        ));
    }

    write_file(&app.join("Cargo.toml"), &manifest);
    write_file(&app.join("src/lib.rs"), lib_rs);
}

/// `std_msgs` that compiles, and `broken_msgs` that breaks the build if it is included.
fn create_std_and_broken_msgs(prefix: &Path) {
    create_mock_interface_crate(
        prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Empty;\n",
        "pub struct Empty;\n",
    );

    create_mock_interface_crate(
        prefix,
        "broken_msgs",
        true,
        &[],
        "THIS IS INVALID RUST SYNTAX {{{{",
        "",
    );
}

/// A `lib.rs` that only compiles when `ros_env` includes `std_msgs`.
const USES_STD_MSGS: &str =
    "pub fn e() -> ros_env::std_msgs::msg::Empty { ros_env::std_msgs::msg::Empty }\n";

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

#[test]
fn unrelated_share_edits_do_not_rebuild_ros_env_but_new_interfaces_do() {
    let tmp = TempDir::new("no-spurious-rerun");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");

    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Empty;\n",
        "pub struct Empty;\n",
    );
    create_mock_interface_crate(
        &prefix,
        "geometry_msgs",
        true,
        &[],
        "pub struct Point;\n",
        "pub struct Point;\n",
    );
    let rosidl_index = prefix.join("share/ament_index/resource_index/rosidl_interfaces");
    write_file(&rosidl_index.join("std_msgs"), "");
    write_file(&rosidl_index.join("geometry_msgs"), "");

    write_app(
        &app,
        "pub fn e() -> ros_env::std_msgs::msg::Empty { ros_env::std_msgs::msg::Empty }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);
    let envs = [
        ("AMENT_PREFIX_PATH", prefixes.as_os_str()),
        ("ROS_ENV_INTERFACES", std::ffi::OsStr::new("std_msgs")),
    ];
    let out1 = cargo_cmd(&app, &["check"], &envs);
    assert_success(&out1, "initial cargo check");

    std::thread::sleep(std::time::Duration::from_millis(50));

    // Touch an unselected package and copy a new non-interface Rust pkg under share/.
    write_file(
        &prefix.join("share/geometry_msgs/rust/Cargo.toml"),
        "[package]\nname = \"geometry_msgs\"\nversion = \"0.1.1\"\nedition = \"2021\"\n\
         [package.metadata.ros-env]\ninclude = true\n",
    );
    write_file(
        &prefix.join("share/unrelated_node/rust/Cargo.toml"),
        "[package]\nname = \"unrelated_node\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );

    let out2 = cargo_cmd(&app, &["check"], &envs);
    assert_success(&out2, "second cargo check after unrelated changes");
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        !stderr2.contains("Compiling ros-env"),
        "ros-env should NOT have recompiled on unrelated share/ edits!\nstderr:\n{stderr2}"
    );

    // Installing a new rosidl interface updates the rosidl_interfaces resource index,
    // which MUST trigger a rerun of ros-env.
    std::thread::sleep(std::time::Duration::from_millis(50));
    write_file(&rosidl_index.join("new_overlay_msgs"), "");
    let out3 = cargo_cmd(&app, &["check"], &envs);
    assert_success(
        &out3,
        "third cargo check after rosidl_interfaces index update",
    );
    let stderr3 = String::from_utf8_lossy(&out3.stderr);
    assert!(
        stderr3.contains("Compiling ros-env"),
        "ros-env should rerun when rosidl_interfaces index changes!\nstderr:\n{stderr3}"
    );
}

#[test]
fn index_watch_detects_rosidl_interfaces_created_later_without_rebuilding_rust_prefixes() {
    let tmp = TempDir::new("late-rosidl-index");
    let overlay_cpp = tmp.path().join("overlay_cpp");
    let overlay_rust = tmp.path().join("overlay_rust");
    let underlay = tmp.path().join("underlay");
    let app = tmp.path().join("app");

    // 1. `overlay_cpp` is a merge-install prefix with a C++ package, no `rosidl_interfaces` yet.
    write_file(
        &overlay_cpp.join("share/ament_index/resource_index/packages/some_cpp_pkg"),
        "",
    );
    // 2. `overlay_rust` is a pure-Rust ament_cargo prefix (has `rust_packages/`, no `rosidl_interfaces/`).
    write_file(
        &overlay_rust.join("share/ament_index/resource_index/packages/some_rust_pkg"),
        "",
    );
    write_file(
        &overlay_rust.join("share/ament_index/resource_index/rust_packages/some_rust_pkg"),
        "",
    );
    // 3. `underlay` provides `std_msgs`. Everything on AMENT_PREFIX_PATH is included.
    create_mock_interface_crate(
        &underlay,
        "std_msgs",
        true,
        &[],
        "pub struct Empty { pub from_overlay: bool }\n",
        "pub struct Empty;\n",
    );
    write_file(
        &underlay.join("share/ament_index/resource_index/rosidl_interfaces/std_msgs"),
        "",
    );

    write_app(
        &app,
        "pub fn e() -> ros_env::std_msgs::msg::Empty { ros_env::std_msgs::msg::Empty { from_overlay: false } }\n",
    );

    let prefixes = join_prefixes(&[&overlay_cpp, &overlay_rust, &underlay]);
    let out1 = cargo_cmd(&app, &["check"], &[("AMENT_PREFIX_PATH", &prefixes)]);
    assert_success(&out1, "initial build");

    std::thread::sleep(std::time::Duration::from_millis(50));

    // Simulating cargo-ament-build rewriting markers in `overlay_rust` must NOT recompile ros-env!
    write_file(
        &overlay_rust.join("share/ament_index/resource_index/packages/some_rust_pkg"),
        "",
    );
    write_file(
        &overlay_rust.join("share/ament_index/resource_index/rust_packages/some_rust_pkg"),
        "",
    );
    let out2 = cargo_cmd(&app, &["check"], &[("AMENT_PREFIX_PATH", &prefixes)]);
    assert_success(&out2, "build after cargo-ament-build marker rewrite");
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        !stderr2.contains("Compiling ros-env"),
        "rewriting rust_packages/packages markers in a Rust prefix should NOT recompile ros-env!\nstderr:\n{stderr2}"
    );

    std::thread::sleep(std::time::Duration::from_millis(50));

    // Now install a shadowing `std_msgs` into `overlay_cpp`, creating `rosidl_interfaces/`
    // for the first time in that prefix: MUST trigger ros-env rerun and pick up the overlay!
    create_mock_interface_crate(
        &overlay_cpp,
        "std_msgs",
        true,
        &[],
        "pub struct Empty { pub from_overlay: bool, pub overlay_only: u8 }\n",
        "pub struct Empty;\n",
    );
    write_file(
        &overlay_cpp.join("share/ament_index/resource_index/rosidl_interfaces/std_msgs"),
        "",
    );
    write_file(
        &app.join("src/lib.rs"),
        "pub fn e() -> ros_env::std_msgs::msg::Empty { ros_env::std_msgs::msg::Empty { from_overlay: true, overlay_only: 1 } }\n",
    );
    let out3 = cargo_cmd(&app, &["check"], &[("AMENT_PREFIX_PATH", &prefixes)]);
    assert_success(
        &out3,
        "build after rosidl_interfaces/ created for the first time in overlay_cpp",
    );
    let stderr3 = String::from_utf8_lossy(&out3.stderr);
    assert!(
        stderr3.contains("Compiling ros-env"),
        "ros-env should have rerun when rosidl_interfaces/ was created in overlay_cpp!\nstderr:\n{stderr3}"
    );
}

#[test]
fn cargo_workspace_dir_selects_what_the_workspace_declares() {
    let tmp = TempDir::new("declared");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");
    let ws = tmp.path().join("ws");
    create_std_and_broken_msgs(&prefix);
    let prefixes = join_prefixes(&[&prefix]);

    // 1. A package declaring `std_msgs` itself.
    write_declaring_app(&app, "app", &["std_msgs"], USES_STD_MSGS);
    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", app.as_os_str()),
        ],
    );
    assert_success(&out, "package declaring std_msgs");

    // 2. A virtual workspace declaring it for all of its members.
    write_file(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"m\"]\nresolver = \"2\"\n\n\
         [workspace.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n",
    );
    write_declaring_app(&ws.join("m"), "m", &[], USES_STD_MSGS);
    let out = cargo_cmd(
        &ws,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", ws.as_os_str()),
        ],
    );
    assert_success(&out, "workspace declaring std_msgs");

    // 3. Declaring a package that is not installed fails, naming who asked for it.
    write_declaring_app(&app, "app", &["std_msgs", "nav_msgs"], USES_STD_MSGS);
    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", app.as_os_str()),
        ],
    );
    assert_failure_contains(
        &out,
        "`nav_msgs`, requested by app",
        "missing declared package",
    );
}

#[test]
fn workspace_without_declarations_still_includes_everything() {
    let tmp = TempDir::new("undeclared");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");
    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Empty;\n",
        "pub struct Empty;\n",
    );
    create_mock_interface_crate(
        &prefix,
        "geometry_msgs",
        true,
        &[],
        "pub struct Point;\n",
        "pub struct Point;\n",
    );
    write_app(
        &app,
        "pub fn p() -> ros_env::geometry_msgs::msg::Point { ros_env::geometry_msgs::msg::Point }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);
    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", app.as_os_str()),
        ],
    );
    assert_success(&out, "CARGO_WORKSPACE_DIR without declarations");
}

#[test]
fn cargo_workspace_dir_of_another_workspace_fails_only_when_it_declares() {
    let tmp = TempDir::new("wrong-ws-dir");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");
    let unrelated = tmp.path().join("unrelated");

    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Empty;\n",
        "pub struct Empty;\n",
    );
    write_file(
        &unrelated.join("Cargo.toml"),
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [package.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n",
    );
    write_file(&unrelated.join("src/lib.rs"), "");
    write_app(&app, USES_STD_MSGS);

    let prefixes = join_prefixes(&[&prefix]);
    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", unrelated.as_os_str()),
        ],
    );
    assert_failure_contains(
        &out,
        "does not depend on",
        "CARGO_WORKSPACE_DIR of another, declaring workspace",
    );

    // The same mistake with a workspace that declares nothing changes nothing.
    write_file(
        &unrelated.join("Cargo.toml"),
        "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let out = cargo_cmd(
        &app,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", unrelated.as_os_str()),
        ],
    );
    assert_success(&out, "CARGO_WORKSPACE_DIR of another, undeclared workspace");
}

#[test]
fn unreadable_dependency_graph_fails_only_a_declaring_workspace() {
    let tmp = TempDir::new("sub-config-patch");
    let prefix = tmp.path().join("ros");
    let ws = tmp.path().join("ws");
    let fake_itoa = tmp.path().join("fake_itoa");
    create_std_and_broken_msgs(&prefix);
    // Keep the include-everything build compiling.
    fs::remove_dir_all(prefix.join("share/broken_msgs")).unwrap();

    // Local crate overriding `itoa` via `[patch.crates-io]` inside member `m/.cargo/config.toml`.
    // `cargo metadata` runs from the workspace root, where that patch is not in effect, so
    // `--locked` rejects the lockfile the build wrote.
    write_file(
        &fake_itoa.join("Cargo.toml"),
        "[package]\nname = \"itoa\"\nversion = \"1.0.99\"\nedition = \"2021\"\n",
    );
    // serde_json, a build dependency of ros-env, uses `itoa::Buffer`.
    write_file(
        &fake_itoa.join("src/lib.rs"),
        "pub struct Buffer;\nimpl Buffer { pub fn new() -> Self { Self } pub fn format<T>(&mut self, _: T) -> &str { \"\" } }\n",
    );
    write_file(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"m\"]\nresolver = \"2\"\n",
    );
    let member = ws.join("m");
    let write_member = |interfaces: &[&str]| {
        write_declaring_app(&member, "m", interfaces, USES_STD_MSGS);
        let manifest = fs::read_to_string(member.join("Cargo.toml")).unwrap();
        write_file(
            &member.join("Cargo.toml"),
            &manifest.replace("[dependencies]\n", "[dependencies]\nitoa = \"1.0.99\"\n"),
        );
    };
    write_file(
        &member.join(".cargo/config.toml"),
        &format!("[patch.crates-io]\nitoa = {{ path = {:?} }}\n", fake_itoa),
    );

    let prefixes = join_prefixes(&[&prefix]);
    let envs = [
        ("AMENT_PREFIX_PATH", prefixes.as_os_str()),
        ("CARGO_WORKSPACE_DIR", ws.as_os_str()),
    ];

    write_member(&["std_msgs"]);
    let out = cargo_cmd(&member, &["check"], &envs);
    assert_failure_contains(
        &out,
        "`.cargo/config.toml` further down",
        "declaring workspace whose graph cannot be read",
    );

    write_member(&[]);
    let out = cargo_cmd(&member, &["check"], &envs);
    assert_success(&out, "undeclared workspace whose graph cannot be read");
}

#[test]
fn dependency_declarations_count_once_the_workspace_declares() {
    let tmp = TempDir::new("dependency-declarations");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");
    let lib = tmp.path().join("geometry_lib");
    create_std_and_broken_msgs(&prefix);
    create_mock_interface_crate(
        &prefix,
        "geometry_msgs",
        true,
        &[],
        "pub struct Point;\n",
        "pub struct Point;\n",
    );

    // A library declaring what it uses, with a key from some newer ros-env.
    write_file(
        &lib.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"geometry_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {:?} }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"geometry_msgs\"]\nfuture-key = true\n",
            ros_env_dir()
        ),
    );
    write_file(
        &lib.join("src/lib.rs"),
        "pub fn p() -> ros_env::geometry_msgs::msg::Point { ros_env::geometry_msgs::msg::Point }\n",
    );

    let write_app_declaring = |interfaces: &[&str]| {
        write_declaring_app(&app, "app", interfaces, USES_STD_MSGS);
        let manifest = fs::read_to_string(app.join("Cargo.toml")).unwrap();
        write_file(
            &app.join("Cargo.toml"),
            &manifest.replace(
                "[dependencies]\n",
                &format!("[dependencies]\ngeometry_lib = {{ path = {lib:?} }}\n"),
            ),
        );
    };

    let prefixes = join_prefixes(&[&prefix]);
    let envs = [
        ("AMENT_PREFIX_PATH", prefixes.as_os_str()),
        ("CARGO_WORKSPACE_DIR", app.as_os_str()),
    ];

    // The app declares only what it uses itself, the library adds `geometry_msgs`.
    write_app_declaring(&["std_msgs"]);
    let out = cargo_cmd(&app, &["check"], &envs);
    assert_success(&out, "app and library declarations");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "ignoring `[package.metadata.ros-env]` in `geometry_lib` key(s) `future-key`"
        ),
        "stderr:\n{stderr}"
    );

    // `ROS_ENV_INTERFACES` takes precedence over every declaration, even one of a package
    // that is not installed.
    write_app_declaring(&["std_msgs", "missing_msgs"]);
    let mut overridden = envs.to_vec();
    overridden.push(("ROS_ENV_INTERFACES", "std_msgs,geometry_msgs".as_ref()));
    let out = cargo_cmd(&app, &["check"], &overridden);
    assert_success(&out, "ROS_ENV_INTERFACES over declarations");

    // Without a declaration of its own, the app is not opted in, so everything is
    // included, `broken_msgs` too.
    write_app_declaring(&[]);
    let out = cargo_cmd(&app, &["check"], &envs);
    assert_failure_contains(&out, "INVALID", "library declarations alone");
}

#[test]
fn optional_dependency_declarations_are_included_when_installed() {
    let tmp = TempDir::new("optional-dependency");
    let min_ros = tmp.path().join("min_ros");
    let full_ros = tmp.path().join("full_ros");
    let app = tmp.path().join("app");
    let nav_lib = tmp.path().join("nav_lib");
    create_std_and_broken_msgs(&min_ros);
    create_std_and_broken_msgs(&full_ros);
    create_mock_interface_crate(
        &full_ros,
        "nav_msgs",
        true,
        &[],
        "pub struct Path;\n",
        "pub struct Path;\n",
    );

    write_file(
        &nav_lib.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"nav_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {:?} }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"nav_msgs\"]\n",
            ros_env_dir()
        ),
    );
    write_file(
        &nav_lib.join("src/lib.rs"),
        "pub fn path() -> ros_env::nav_msgs::msg::Path { ros_env::nav_msgs::msg::Path }\n",
    );

    let write_app_with_nav_features = |default_features: &str| {
        write_declaring_app(&app, "app", &["std_msgs"], USES_STD_MSGS);
        let manifest = fs::read_to_string(app.join("Cargo.toml")).unwrap();
        write_file(
            &app.join("Cargo.toml"),
            &manifest.replace(
                "[dependencies]\n",
                &format!(
                    "[features]\ndefault = [{default_features}]\nnav = [\"dep:nav_lib\"]\n\n\
                     [dependencies]\nnav_lib = {{ path = {nav_lib:?}, optional = true }}\n"
                ),
            ),
        );
    };
    let min_prefixes = join_prefixes(&[&min_ros]);
    let full_prefixes = join_prefixes(&[&full_ros]);

    // Behind a feature that is off by default, `nav_msgs` is optional: skipped with a
    // warning when it is not installed, and included when it is.
    write_app_with_nav_features("");
    let out = cargo_cmd(&app, &["check"], &[("AMENT_PREFIX_PATH", &min_prefixes)]);
    assert_success(&out, "optional nav_msgs not installed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "skipping optional interface `nav_msgs` (requested by nav_lib): not found on \
             AMENT_PREFIX_PATH"
        ),
        "stderr:\n{stderr}"
    );

    let out = cargo_cmd(
        &app,
        &["check", "--features", "nav"],
        &[("AMENT_PREFIX_PATH", &full_prefixes)],
    );
    assert_success(&out, "optional nav_msgs installed");

    // A feature enabled by default makes `nav_msgs` required.
    write_app_with_nav_features("\"nav\"");
    let out = cargo_cmd(&app, &["check"], &[("AMENT_PREFIX_PATH", &min_prefixes)]);
    assert_failure_contains(
        &out,
        "`nav_msgs`, requested by nav_lib",
        "optional dependency enabled by default",
    );
}

#[test]
fn dev_interfaces_are_included_only_when_building_tests() {
    let tmp = TempDir::new("dev-interfaces");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");
    let lib = tmp.path().join("std_lib");
    create_std_and_broken_msgs(&prefix);
    create_mock_interface_crate(
        &prefix,
        "test_msgs",
        true,
        &[],
        "pub struct Basic;\n",
        "pub struct Basic;\n",
    );

    // A dependency's dev-interfaces are for its own tests, never for the workspace's.
    write_file(
        &lib.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"std_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {ros_env:?} }}\n\n\
             [dev-dependencies]\nros-env = {{ path = {ros_env:?}, features = [\"dev-interfaces\"] }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n\
             dev-interfaces = [\"missing_msgs\"]\n",
            ros_env = ros_env_dir()
        ),
    );
    write_file(&lib.join("src/lib.rs"), USES_STD_MSGS);

    // The app declares nothing but dev-interfaces, which still opts it in.
    write_file(
        &app.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {ros_env:?} }}\nstd_lib = {{ path = {lib:?} }}\n\n\
             [dev-dependencies]\nros-env = {{ path = {ros_env:?}, features = [\"dev-interfaces\"] }}\n\n\
             [package.metadata.ros-env]\ndev-interfaces = [\"test_msgs\"]\n",
            ros_env = ros_env_dir()
        ),
    );
    write_file(
        &app.join("src/lib.rs"),
        "#[test]\nfn uses_test_msgs() { let _ = ros_env::test_msgs::msg::Basic; }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);
    let envs = [("AMENT_PREFIX_PATH", prefixes.as_os_str())];
    let out = cargo_cmd(&app, &["check"], &envs);
    assert_success(&out, "cargo check without dev-interfaces");
    let generated = generated_interfaces(&app.join("target"));
    assert_packages(&generated, &["std_msgs"], &["test_msgs"]);

    let out = cargo_cmd(&app, &["test"], &envs);
    assert_success(&out, "cargo test with dev-interfaces");
}

#[test]
fn virtual_workspace_resolver_1_explains_why_dev_interfaces_leak() {
    let tmp = TempDir::new("resolver-1-dev-interfaces");
    let prefix = tmp.path().join("ros");
    let ws = tmp.path().join("ws");
    create_std_and_broken_msgs(&prefix);

    // Without `resolver = "2"`, a virtual workspace uses resolver 1, which enables the
    // features of dev-dependencies in every build.
    write_file(&ws.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n");
    write_file(
        &ws.join("app/Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {ros_env:?} }}\n\n\
             [dev-dependencies]\nros-env = {{ path = {ros_env:?}, features = [\"dev-interfaces\"] }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n\
             dev-interfaces = [\"missing_msgs\"]\n",
            ros_env = ros_env_dir()
        ),
    );
    write_file(&ws.join("app/src/lib.rs"), USES_STD_MSGS);

    let prefixes = join_prefixes(&[&prefix]);
    let out = cargo_cmd(&ws, &["check"], &[("AMENT_PREFIX_PATH", &prefixes)]);
    assert_failure_contains(
        &out,
        "enables the `dev-interfaces` feature during `cargo build`",
        "virtual workspace with resolver 1",
    );
}

/// Write a virtual workspace whose members each declare the given interfaces.
fn write_declaring_workspace(ws: &Path, members: &[(&str, &[&str])]) {
    let names: Vec<&str> = members.iter().map(|(name, _)| *name).collect();

    write_file(
        &ws.join("Cargo.toml"),
        &format!("[workspace]\nmembers = {names:?}\nresolver = \"2\"\n"),
    );

    for (name, interfaces) in members {
        write_declaring_app(&ws.join(name), name, interfaces, "");
    }
}

#[test]
fn ros_env_packages_scopes_the_build_to_some_members() {
    let tmp = TempDir::new("ros-env-packages");
    let prefix = tmp.path().join("ros");
    let ws = tmp.path().join("ws");
    create_std_and_broken_msgs(&prefix);
    write_declaring_workspace(&ws, &[("app", &["std_msgs"]), ("tool", &["driver_msgs"])]);
    write_file(&ws.join("app/src/lib.rs"), USES_STD_MSGS);

    let prefixes = join_prefixes(&[&prefix]);
    let check_app = |packages: Option<&str>, extra_args: &[&str]| {
        let mut envs = vec![("AMENT_PREFIX_PATH", prefixes.as_os_str())];
        if let Some(packages) = packages {
            envs.push(("ROS_ENV_PACKAGES", packages.as_ref()));
        }
        let args = [&["check", "-p", "app"], extra_args].concat();
        cargo_cmd(&ws, &args, &envs)
    };

    // Every member's declarations are required, so `tool`'s missing interface fails a
    // build of `app` alone, with a hint.
    assert_failure_contains(
        &check_app(None, &[]),
        "ROS_ENV_PACKAGES=<pkg> cargo build -p <pkg>",
        "unscoped build of one member",
    );

    let out = check_app(Some("app"), &[]);
    assert_success(&out, "ROS_ENV_PACKAGES=app");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("skipping optional interface `driver_msgs` (requested by tool)"),
        "stderr:\n{stderr}"
    );

    assert_failure_contains(
        &check_app(Some("ap"), &[]),
        "`ROS_ENV_PACKAGES` names ap, which are not members",
        "misspelled member",
    );

    // Without the workspace, the scope cannot be honored.
    let outside = tmp.path().join("outside");
    assert_failure_contains(
        &check_app(Some("app"), &["--target-dir", outside.to_str().unwrap()]),
        "`ROS_ENV_PACKAGES` is set, but `ros-env` could not locate",
        "ROS_ENV_PACKAGES with an unlocated workspace",
    );
}

#[test]
fn cargo_workspace_dir_of_a_member_scopes_the_build_to_it() {
    // Like colcon building `b` before `a_msgs`, which `a` declares, is installed.
    let tmp = TempDir::new("member-workspace-dir");
    let prefix = tmp.path().join("ros");
    let ws = tmp.path().join("ws");
    let target = tmp.path().join("build/b");
    create_std_and_broken_msgs(&prefix);
    write_declaring_workspace(&ws, &[("a", &["a_msgs"]), ("b", &["std_msgs"])]);
    write_file(
        &ws.join("a/src/lib.rs"),
        "pub fn a() -> ros_env::a_msgs::msg::A { ros_env::a_msgs::msg::A }\n",
    );
    write_file(&ws.join("b/src/lib.rs"), USES_STD_MSGS);
    write_file(
        &ws.join("b/.cargo/config.toml"),
        "[env]\nCARGO_WORKSPACE_DIR = { value = \"\", relative = true }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);
    let manifest = ws.join("b/Cargo.toml");
    let check_b = |packages: Option<&str>| {
        let mut envs = vec![("AMENT_PREFIX_PATH", prefixes.as_os_str())];
        if let Some(packages) = packages {
            envs.push(("ROS_ENV_PACKAGES", packages.as_ref()));
        }
        let args = [
            "check",
            "--manifest-path",
            manifest.to_str().unwrap(),
            "--target-dir",
            target.to_str().unwrap(),
        ];
        cargo_cmd(&ws.join("b"), &args, &envs)
    };

    assert_success(&check_b(None), "member named by CARGO_WORKSPACE_DIR");
    assert_failure_contains(
        &check_b(Some("a,b")),
        "`a_msgs`, requested by a",
        "ROS_ENV_PACKAGES takes precedence",
    );

    // Once `a_msgs` is installed, the scope does not get in the way of building `a`: from
    // `b/`, where the configuration scopes builds to `b`, or with a stale
    // `ROS_ENV_PACKAGES`.
    create_mock_interface_crate(
        &prefix,
        "a_msgs",
        true,
        &[],
        "pub struct A;\n",
        "pub struct A;\n",
    );
    let in_tree = |cwd: &Path, args: &[&str], packages: Option<&str>| {
        let mut envs = vec![("AMENT_PREFIX_PATH", prefixes.as_os_str())];
        if let Some(packages) = packages {
            envs.push(("ROS_ENV_PACKAGES", packages.as_ref()));
        }
        cargo_cmd(cwd, &[&["check"], args].concat(), &envs)
    };
    let b = ws.join("b");
    assert_success(&in_tree(&b, &["--workspace"], None), "--workspace from b/");
    assert_success(&in_tree(&b, &["-p", "a"], None), "-p a from b/");
    assert_success(
        &in_tree(&ws, &["-p", "a"], Some("b")),
        "-p a with ROS_ENV_PACKAGES=b",
    );

    // What the workspace declares is for every member.
    let root = fs::read_to_string(ws.join("Cargo.toml")).unwrap();
    write_file(
        &ws.join("Cargo.toml"),
        &format!("{root}\n[workspace.metadata.ros-env]\ninterfaces = [\"missing_msgs\"]\n"),
    );
    assert_failure_contains(
        &check_b(None),
        "`missing_msgs`, requested by the workspace",
        "workspace declarations in a member build",
    );
}

#[test]
fn plain_cargo_build_finds_the_workspace_from_out_dir() {
    let tmp = TempDir::new("inferred");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");
    create_std_and_broken_msgs(&prefix);
    write_declaring_app(&app, "app", &["std_msgs"], USES_STD_MSGS);

    let prefixes = join_prefixes(&[&prefix]);
    let out = cargo_cmd(&app, &["check"], &[("AMENT_PREFIX_PATH", &prefixes)]);
    assert_success(&out, "declaring package without CARGO_WORKSPACE_DIR");
}

#[test]
fn external_target_dir_falls_back_to_all_marked_packages_with_warning() {
    let tmp = TempDir::new("external-target-fallback");
    let prefix = tmp.path().join("ros");
    let app = tmp.path().join("app");
    let external_target = tmp.path().join("outside_target");

    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Bool;\n",
        "pub struct Bool;\n",
    );
    // Non-interface package must be ignored by fallback
    create_mock_interface_crate(&prefix, "rclrs", false, &[], "INVALID RUST {{{", "");

    write_file(
        &app.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {:?} }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n",
            ros_env_dir()
        ),
    );
    write_file(
        &app.join("src/lib.rs"),
        "pub fn b() -> ros_env::std_msgs::msg::Bool { ros_env::std_msgs::msg::Bool }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);
    let out = cargo_cmd(
        &app,
        &["check", "--target-dir", external_target.to_str().unwrap()],
        &[("AMENT_PREFIX_PATH", &prefixes)],
    );
    assert_success(&out, "external target dir fallback");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("CARGO_WORKSPACE_DIR"),
        "expected fallback warning mentioning CARGO_WORKSPACE_DIR, got:\n{stderr}"
    );
}

#[test]
fn broken_ancestor_cargo_toml_above_external_target_dir_falls_back() {
    let tmp = TempDir::new("broken-ancestor");
    let prefix = tmp.path().join("ros");
    let outer = tmp.path().join("outer");
    let app = tmp.path().join("app");

    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Bool;\n",
        "pub struct Bool;\n",
    );

    // Deliberately invalid Cargo.toml sitting above external target directories
    // (while `app` itself lives in a sibling directory so outer Cargo ignores `outer/`).
    write_file(&outer.join("Cargo.toml"), "key =\n");

    write_file(
        &app.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {:?} }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n",
            ros_env_dir()
        ),
    );
    write_file(
        &app.join("src/lib.rs"),
        "pub fn b() -> ros_env::std_msgs::msg::Bool { ros_env::std_msgs::msg::Bool }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);

    // Two levels below broken outer/Cargo.toml
    let tgt_deep = outer.join("mid/tgt");
    let out = cargo_cmd(
        &app,
        &["check", "--target-dir", tgt_deep.to_str().unwrap()],
        &[("AMENT_PREFIX_PATH", &prefixes)],
    );
    assert_success(
        &out,
        "fallback with broken Cargo.toml two levels above target dir",
    );

    // Directly inside outer/ (one level below broken outer/Cargo.toml)
    let tgt_direct = outer.join("tgt");
    let out = cargo_cmd(
        &app,
        &["check", "--target-dir", tgt_direct.to_str().unwrap()],
        &[("AMENT_PREFIX_PATH", &prefixes)],
    );
    assert_success(
        &out,
        "fallback with broken Cargo.toml directly above target dir",
    );
}

#[test]
fn root_package_workspace_includes_sibling_member_interfaces() {
    let tmp = TempDir::new("root-pkg-ws");
    let prefix = tmp.path().join("ros");
    let ws = tmp.path().join("ws");

    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Empty;\n",
        "pub struct Empty;\n",
    );
    create_mock_interface_crate(
        &prefix,
        "sensor_msgs",
        true,
        &[],
        "pub struct Imu;\n",
        "pub struct Imu;\n",
    );

    let ros_env = ros_env_dir();
    write_file(
        &ws.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [workspace]\nmembers = [\"tool\"]\n\n\
             [dependencies]\nros-env = {{ path = {:?} }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n",
            ros_env
        ),
    );
    write_file(
        &ws.join("src/lib.rs"),
        "pub fn e() -> ros_env::std_msgs::msg::Empty { ros_env::std_msgs::msg::Empty }\n",
    );

    write_file(
        &ws.join("tool/Cargo.toml"),
        &format!(
            "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\nros-env = {{ path = {:?} }}\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"sensor_msgs\"]\n",
            ros_env
        ),
    );
    write_file(
        &ws.join("tool/src/lib.rs"),
        "pub fn imu() -> ros_env::sensor_msgs::msg::Imu { ros_env::sensor_msgs::msg::Imu }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);

    // 1. In-tree OUT_DIR build of sibling member `tool` must include `sensor_msgs`.
    let out = cargo_cmd(
        &ws,
        &["check", "-p", "tool"],
        &[("AMENT_PREFIX_PATH", &prefixes)],
    );
    assert_success(&out, "cargo check -p tool in root-package workspace");

    // 2. Explicit CARGO_WORKSPACE_DIR pointing at workspace root must also include `tool`.
    let out = cargo_cmd(
        &ws,
        &["check", "-p", "tool"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", ws.as_os_str()),
        ],
    );
    assert_success(
        &out,
        "cargo check -p tool with CARGO_WORKSPACE_DIR at root-package workspace root",
    );

    // 3. `ROS_ENV_PACKAGES` scopes the build to the root package, so an interface that
    //    only `tool` declares need not be installed.
    let without_sensor_msgs = tmp.path().join("ros_without_sensor_msgs");
    create_std_and_broken_msgs(&without_sensor_msgs);
    let prefixes = join_prefixes(&[&without_sensor_msgs]);
    let out = cargo_cmd(
        &ws,
        &["check", "-p", "app"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("ROS_ENV_PACKAGES", std::ffi::OsStr::new("app")),
        ],
    );
    assert_success(&out, "ROS_ENV_PACKAGES=app in a root-package workspace");
}

#[test]
fn member_cargo_config_patch_below_workspace_root_errors_instead_of_silent_fallback() {
    let tmp = TempDir::new("sub-config-patch");
    let prefix = tmp.path().join("ros");
    let ws = tmp.path().join("ws");
    let fake_itoa = tmp.path().join("fake_itoa");

    create_mock_interface_crate(
        &prefix,
        "std_msgs",
        true,
        &[],
        "pub struct Empty;\n",
        "pub struct Empty;\n",
    );
    create_mock_interface_crate(
        &prefix,
        "extra_msgs",
        true,
        &[],
        "pub struct Extra;\n",
        "pub struct Extra;\n",
    );

    // Local crate overriding `itoa` via `[patch.crates-io]` inside member `m/.cargo/config.toml`.
    write_file(
        &fake_itoa.join("Cargo.toml"),
        "[package]\nname = \"itoa\"\nversion = \"1.0.99\"\nedition = \"2021\"\n",
    );
    write_file(
        &fake_itoa.join("src/lib.rs"),
        "pub struct Buffer;\nimpl Buffer { pub fn new() -> Self { Self } pub fn format<T>(&mut self, _: T) -> &str { \"\" } }\n",
    );

    let ros_env = ros_env_dir();
    write_file(
        &ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"m\"]\nresolver = \"2\"\n",
    );
    write_file(
        &ws.join("m/Cargo.toml"),
        &format!(
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\n\
             ros-env = {{ path = {:?} }}\n\
             itoa = \"1.0.99\"\n\n\
             [package.metadata.ros-env]\ninterfaces = [\"std_msgs\"]\n",
            ros_env
        ),
    );
    write_file(
        &ws.join("m/.cargo/config.toml"),
        &format!("[patch.crates-io]\nitoa = {{ path = {:?} }}\n", fake_itoa),
    );
    write_file(
        &ws.join("m/src/lib.rs"),
        "pub fn e() -> ros_env::std_msgs::msg::Empty { ros_env::std_msgs::msg::Empty }\n",
    );

    let prefixes = join_prefixes(&[&prefix]);
    let member_dir = ws.join("m");

    // Building from `ws/m` without CARGO_WORKSPACE_DIR: `ws/Cargo.lock` contains this
    // `ros-env`, so metadata failing `--locked` (because `m/.cargo/config.toml` is below
    // `ws/`) MUST fail loudly with the config hint rather than silently falling back!
    let out = cargo_cmd(&member_dir, &["check"], &[("AMENT_PREFIX_PATH", &prefixes)]);
    assert_failure_contains(
        &out,
        "`.cargo/config.toml` further down",
        "member-level .cargo/config.toml patch must fail loudly instead of silent fallback",
    );

    // Following the hint (pointing CARGO_WORKSPACE_DIR at `ws/m`) succeeds cleanly!
    let out_fixed = cargo_cmd(
        &member_dir,
        &["check"],
        &[
            ("AMENT_PREFIX_PATH", &prefixes),
            ("CARGO_WORKSPACE_DIR", member_dir.as_os_str()),
        ],
    );
    assert_success(&out_fixed, "cargo check with CARGO_WORKSPACE_DIR at ws/m");
}
