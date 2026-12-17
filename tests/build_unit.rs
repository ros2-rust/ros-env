//! Unit tests for the build script modules, compiled in directly with `#[path]`.

// Not every helper is exercised by the tests.
#[allow(dead_code)]
#[path = "../build/cargo.rs"]
mod cargo;
#[path = "../build/codegen.rs"]
mod codegen;
#[allow(dead_code)]
#[path = "../build/interfaces.rs"]
mod interfaces;
// Each test binary uses only some of the shared helpers.
#[allow(dead_code)]
mod common;

use crate::cargo::{CargoMetadata, ConsumerWorkspace};
use crate::codegen::{render_interfaces, write_if_changed};
use crate::interfaces::{
    EnvironmentRequests, InterfaceRegistry, InterfaceRequests, InterfaceSelection,
    SelectedInterface, WorkspaceRequests, WorkspaceScope,
};
use common::{TempDir, write_file, write_generated_manifest};
use serde_json::json;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

/// The metadata of a package that declares `interfaces`, as `cargo metadata` reports it.
fn declares(interfaces: &[&str]) -> serde_json::Value {
    json!({ "ros-env": { "interfaces": interfaces } })
}

/// Deserialize mock `cargo metadata` output, panicking if it does not fit
/// `CargoMetadata`.
fn parse_metadata(value: serde_json::Value) -> CargoMetadata {
    serde_json::from_value(value).expect("valid mock CargoMetadata JSON")
}

/// Lay out a generated crate the way `rosidl_generator_rs` installs it and return the
/// package as codegen sees it.
fn mock_interface(
    prefix: &Path,
    package: &str,
    star_deps: &[&str],
    kinds: &[&str],
) -> SelectedInterface {
    let rust_dir = prefix.join("share").join(package).join("rust");
    write_file(&rust_dir.join("src/lib.rs"), "// standalone lib.rs\n");

    for kind in kinds {
        write_file(
            &rust_dir.join(format!("src/{kind}.rs")),
            &format!("pub struct Dummy_{package}_{kind};\n"),
        );

        write_file(
            &rust_dir.join(format!("src/{kind}/rmw.rs")),
            &format!("pub struct DummyRmw_{package}_{kind};\n"),
        );
    }

    SelectedInterface {
        name: package.to_owned(),
        cargo_toml: rust_dir.join("Cargo.toml"),
        rust_dir,
        dependencies: star_deps.iter().map(|dep| (*dep).to_owned()).collect(),
    }
}

#[test]
fn codegen_sorts_modules_ignores_non_rs_and_validates_rmw() {
    let tmp = TempDir::new("codegen");
    let prefix = tmp.path().join("ros");
    let example = mock_interface(
        &prefix,
        "example_interfaces",
        &["std_msgs"],
        &["srv", "msg", "action"],
    );
    let std_msgs = mock_interface(&prefix, "std_msgs", &[], &["msg"]);

    // Plant non-.rs junk files in src/ (e.g. macOS .DS_Store, editor backup)
    let src_dir = prefix.join("share/example_interfaces/rust/src");
    write_file(&src_dir.join(".DS_Store"), "junk");
    write_file(&src_dir.join("msg.rs.bak"), "junk");
    write_file(&src_dir.join("rmw.rs"), "// top-level rmw ignored");

    // Packages are rendered by name whatever order they were discovered in.
    let selection = InterfaceSelection::new(vec![std_msgs, example]);
    let rendered = render_interfaces(&selection).unwrap();
    assert!(!rendered.contains("DS_Store"), "rendered:\n{rendered}");
    assert!(!rendered.contains(".bak"), "rendered:\n{rendered}");
    assert!(
        rendered.find("pub mod example_interfaces").unwrap()
            < rendered.find("pub mod std_msgs").unwrap(),
        "rendered:\n{rendered}"
    );

    // Modules must be deterministically sorted: action, msg, srv
    let action_pos = rendered.find("pub mod action").unwrap();
    let msg_pos = rendered.find("pub mod msg").unwrap();
    let srv_pos = rendered.find("pub mod srv").unwrap();
    assert!(
        action_pos < msg_pos && msg_pos < srv_pos,
        "rendered:\n{rendered}"
    );
    assert!(rendered.contains("use crate::std_msgs;"));

    // Missing rmw.rs must fail clearly rather than emitting broken include!
    fs::remove_file(src_dir.join("action/rmw.rs")).unwrap();
    let err = render_interfaces(&selection).unwrap_err();
    assert!(err.contains("rmw.rs"), "got: {err}");
}

#[test]
fn write_if_changed_preserves_mtime_when_content_identical() {
    let tmp = TempDir::new("write-if-changed");
    let out = tmp.path().join("interfaces.rs");

    write_if_changed(&out, "pub mod a {}\n").unwrap();
    let mtime1 = fs::metadata(&out).unwrap().modified().unwrap();

    thread::sleep(Duration::from_millis(50));
    write_if_changed(&out, "pub mod a {}\n").unwrap();
    let mtime2 = fs::metadata(&out).unwrap().modified().unwrap();
    assert_eq!(mtime1, mtime2, "identical write should not touch file");

    thread::sleep(Duration::from_millis(50));
    write_if_changed(&out, "pub mod b {}\n").unwrap();
    let mtime3 = fs::metadata(&out).unwrap().modified().unwrap();
    assert_ne!(mtime1, mtime3, "changed write should update file");
}

#[test]
fn codegen_escapes_quotes_and_rejects_non_utf8_in_include_paths() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let tmp = TempDir::new("codegen-escape");

    // 1. Path containing a literal `"` must be escaped in `include!(...)`.
    let quoted_prefix = tmp.path().join("ros\"quoted");
    let selection = InterfaceSelection::new(vec![mock_interface(
        &quoted_prefix,
        "std_msgs",
        &[],
        &["msg"],
    )]);

    let rendered = render_interfaces(&selection).unwrap();
    assert!(
        rendered.contains(r#"ros\"quoted"#),
        "expected escaped quote in rendered include!:\n{rendered}"
    );

    // 2. Non-UTF-8 path must fail clearly rather than silently substituting U+FFFD.
    let mut bad_name = b"ros_".to_vec();
    bad_name.push(0xff);
    let non_utf8_prefix = tmp.path().join(OsString::from_vec(bad_name));
    let selection = InterfaceSelection::new(vec![mock_interface(
        &non_utf8_prefix,
        "std_msgs",
        &[],
        &["msg"],
    )]);

    let err = render_interfaces(&selection).unwrap_err();
    assert!(err.contains("UTF-8"), "got: {err}");
}

#[test]
fn everything_reports_skipped_packages_and_prefers_overlays() {
    let tmp = TempDir::new("everything");
    let overlay = tmp.path().join("overlay");
    let underlay = tmp.path().join("underlay");

    // Overlay wins over the underlay copy of the same package.
    write_generated_manifest(&overlay, "std_msgs", true, &["builtin_interfaces"]);
    write_generated_manifest(&underlay, "std_msgs", true, &[]);
    // Transitive `*` dependencies are included without the marker.
    write_generated_manifest(&underlay, "builtin_interfaces", false, &[]);
    // Unmarked and not depended on: an ordinary ament_cargo package, silently ignored.
    write_generated_manifest(&underlay, "some_node", false, &[]);
    // Unparsable manifest, and a package that depends on it.
    write_file(
        &underlay.join("share/broken_msgs/rust/Cargo.toml"),
        "[package\nname = ",
    );
    write_generated_manifest(&underlay, "needs_broken_msgs", true, &["broken_msgs"]);
    // Dependency that is not installed at all.
    write_generated_manifest(&underlay, "stranded_msgs", true, &["missing_msgs"]);
    // Not a valid module name.
    write_generated_manifest(&underlay, "bad-name_msgs", true, &[]);

    let registry = InterfaceRegistry::discover_from_prefixes(&[overlay.clone(), underlay]);
    let (selection, excluded) = registry.everything();

    let names: Vec<&str> = selection
        .packages()
        .iter()
        .map(|pkg| pkg.name.as_str())
        .collect();
    assert_eq!(names, ["builtin_interfaces", "std_msgs"]);
    let std_msgs = &selection.packages()[1];
    assert!(
        std_msgs.rust_dir.starts_with(&overlay),
        "{:?}",
        std_msgs.rust_dir
    );
    assert_eq!(std_msgs.dependencies, ["builtin_interfaces"]);

    let excluded = excluded.join("\n");
    for expected in [
        "`broken_msgs`, failed to parse generated manifest",
        "broken_msgs/rust/Cargo.toml",
        "`needs_broken_msgs`, it needs `broken_msgs`",
        "`stranded_msgs`, it needs `missing_msgs`",
        "`bad-name_msgs`, its name is not a valid Rust module name",
    ] {
        assert!(
            excluded.contains(expected),
            "missing `{expected}` in:\n{excluded}"
        );
    }
    assert!(!excluded.contains("some_node"), "{excluded}");
}

#[test]
fn environment_requests_parses_wildcard_and_lists() {
    assert!(EnvironmentRequests::parse("   ").is_none());
    assert!(matches!(
        EnvironmentRequests::parse("*"),
        Some(Ok(EnvironmentRequests::Everything))
    ));
    assert!(matches!(
        EnvironmentRequests::parse(" std_msgs, sensor_msgs\tgeometry_msgs "),
        Some(Ok(EnvironmentRequests::Packages(_)))
    ));

    let err = EnvironmentRequests::parse("*, std_msgs")
        .unwrap()
        .unwrap_err();
    assert!(err.contains("*"), "got: {err}");

    let err = EnvironmentRequests::parse(" , ").unwrap().unwrap_err();
    assert!(err.contains("names no interface packages"), "got: {err}");

    let err = EnvironmentRequests::parse("sensor-msgs")
        .unwrap()
        .unwrap_err();
    assert!(err.contains("sensor_msgs"), "should hint underscore: {err}");

    let err = EnvironmentRequests::parse("std_msgs/msg/Header")
        .unwrap()
        .unwrap_err();
    assert!(err.contains("package"), "got: {err}");
}

#[test]
fn resolve_parses_lazily_checks_include_marker_and_respects_overlays() {
    let tmp = TempDir::new("registry-resolve");
    let overlay = tmp.path().join("overlay");
    let underlay = tmp.path().join("underlay");

    // Overlay shadows std_msgs. The underlay provides builtin_interfaces without
    // `include = true`, like older distro crates do for transitive dependencies.
    write_generated_manifest(&overlay, "std_msgs", true, &["builtin_interfaces"]);
    write_generated_manifest(&underlay, "std_msgs", true, &[]);
    write_generated_manifest(&underlay, "builtin_interfaces", false, &[]);

    // Unrequested corrupt manifest must NOT break resolution.
    write_file(
        &underlay.join("share/broken_pkg/rust/Cargo.toml"),
        "this is [[[ not valid toml",
    );

    // Non-generated ament_cargo Rust package (like rclrs) has no `include = true`.
    write_generated_manifest(&underlay, "rclrs", false, &[]);
    // A generated package whose dependency is not installed.
    write_generated_manifest(&underlay, "stranded_msgs", true, &["missing_msgs"]);

    let registry = InterfaceRegistry::discover_from_prefixes(&[overlay.clone(), underlay.clone()]);

    // 1. Valid request expands transitive dep and picks overlay over underlay
    let mut reqs = InterfaceRequests::default();
    reqs.add_required("std_msgs", "my_node");
    let selection = registry.resolve(&reqs).unwrap().0;
    let names: Vec<&str> = selection
        .packages()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, vec!["builtin_interfaces", "std_msgs"]);
    let std_pkg = &selection.packages()[1];
    assert!(
        std_pkg.rust_dir.starts_with(&overlay),
        "{:?}",
        std_pkg.rust_dir
    );
    assert_eq!(std_pkg.dependencies, vec!["builtin_interfaces"]);

    // 2. Requesting a non-generated Rust package (rclrs) fails with clear diagnostic
    let mut bad_reqs = InterfaceRequests::default();
    bad_reqs.add_required("rclrs", "my_node");
    let err = registry
        .resolve(&bad_reqs)
        .err()
        .expect("should reject rclrs");
    assert!(err.contains("rclrs"), "got: {err}");
    assert!(err.contains("include = true"), "got: {err}");

    // 3. Requesting a corrupt manifest fails naming the file path (not swallowed!)
    let mut corrupt_reqs = InterfaceRequests::default();
    corrupt_reqs.add_required("broken_pkg", "my_node");
    let err = registry
        .resolve(&corrupt_reqs)
        .err()
        .expect("should report corrupt Cargo.toml");
    assert!(err.contains("broken_pkg"), "got: {err}");
    assert!(err.contains("Cargo.toml"), "got: {err}");

    // 4. Missing packages, requested or needed by one, are listed together.
    let mut missing_reqs = InterfaceRequests::default();
    missing_reqs.add_required("stranded_msgs", "my_node");
    missing_reqs.add_required("nav_msgs", "my_node");
    let err = registry
        .resolve(&missing_reqs)
        .err()
        .expect("should report missing packages");
    assert!(
        err.contains("`nav_msgs`, requested by my_node"),
        "got: {err}"
    );
    assert!(
        err.contains("`missing_msgs`, required by interface package `stranded_msgs`"),
        "got: {err}"
    );
}

#[test]
fn resolve_includes_available_optional_requests_and_warns_about_the_rest() {
    let tmp = TempDir::new("registry-optional");
    let prefix = tmp.path().join("prefix");
    write_generated_manifest(&prefix, "std_msgs", true, &["builtin_interfaces"]);
    write_generated_manifest(&prefix, "builtin_interfaces", false, &[]);
    write_generated_manifest(&prefix, "stranded_msgs", true, &["missing_msgs"]);
    write_generated_manifest(&prefix, "rclrs", false, &[]);
    let registry = InterfaceRegistry::discover_from_prefixes(&[prefix]);

    let mut reqs = InterfaceRequests::default();
    reqs.add_optional("std_msgs", "lib_a");
    reqs.add_optional("stranded_msgs", "lib_a");
    reqs.add_optional("nav_msgs", "lib_b");
    reqs.add_optional("rclrs", "lib_b");
    let (selection, warnings) = registry.resolve(&reqs).unwrap();

    let names: Vec<&str> = selection
        .packages()
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, ["builtin_interfaces", "std_msgs"]);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(
        warnings[0].contains("`nav_msgs` (requested by lib_b): not found"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("`rclrs`") && warnings[1].contains("include = true"),
        "{warnings:?}"
    );
    assert!(
        warnings[2].contains("`stranded_msgs`") && warnings[2].contains("needs `missing_msgs`"),
        "{warnings:?}"
    );

    // A package requested both ways is required, whatever the order, and keeps every
    // requester.
    let mut reqs = InterfaceRequests::default();
    reqs.add_optional("nav_msgs", "lib_b");
    reqs.add_required("nav_msgs", "app");
    reqs.add_required("std_msgs", "app");
    reqs.add_optional("std_msgs", "lib_a");
    assert_eq!(
        format!("{reqs:?}"),
        "InterfaceRequests { required: {\"nav_msgs\": {\"app\", \"lib_b\"}, \
         \"std_msgs\": {\"app\", \"lib_a\"}}, optional: {} }"
    );
    let err = registry.resolve(&reqs).err().expect("nav_msgs is required");
    assert!(
        err.contains("`nav_msgs`, requested by app, lib_b"),
        "got: {err}"
    );
}

#[test]
fn explicit_dir_requires_an_absolute_path_with_a_manifest() {
    let tmp = TempDir::new("explicit-ws");
    let ws = tmp.path().join("ws");
    write_file(&ws.join("Cargo.toml"), "[workspace]\n");

    assert_eq!(ConsumerWorkspace::explicit_dir(None), Ok(None));
    assert_eq!(
        ConsumerWorkspace::explicit_dir(Some(OsStr::new(""))),
        Ok(None)
    );
    assert_eq!(
        ConsumerWorkspace::explicit_dir(Some(ws.as_os_str())),
        Ok(Some(ws.clone()))
    );

    let err = ConsumerWorkspace::explicit_dir(Some(OsStr::new("relative/ws"))).unwrap_err();
    assert!(err.contains("relative"), "got: {err}");

    let err = ConsumerWorkspace::explicit_dir(Some(tmp.path().as_os_str())).unwrap_err();
    assert!(err.contains("does not contain a Cargo.toml"), "got: {err}");
}

#[test]
fn ros_env_package_id_finds_this_ros_env_in_the_graph() {
    let tmp = TempDir::new("validate");
    let ros_env = tmp.path().join("ros-env/Cargo.toml");
    let app = tmp.path().join("app/Cargo.toml");
    write_file(&ros_env, "");
    write_file(&app, "");

    let graph = parse_metadata(json!({
        "packages": [
            { "id": "app", "name": "app", "manifest_path": app },
            { "id": "ros-env", "name": "ros-env", "manifest_path": ros_env },
        ],
        "workspace_members": ["app"],
        "workspace_root": tmp.path().join("app"), "target_directory": "/ws/target",
    }));
    assert_eq!(graph.ros_env_package_id(&ros_env), Ok("ros-env".to_owned()));

    let unrelated = parse_metadata(json!({
        "packages": [{ "id": "app", "name": "app", "manifest_path": app }],
        "workspace_members": ["app"],
        "workspace_root": tmp.path().join("app"), "target_directory": "/ws/target",
    }));
    let err = unrelated.ros_env_package_id(&ros_env).unwrap_err();
    assert!(
        err.contains("does not depend on this `ros-env`"),
        "got: {err}"
    );
}

#[test]
fn extract_collects_workspace_and_member_declarations() {
    let metadata = parse_metadata(json!({
        "packages": [
            {
                "id": "a", "name": "a", "manifest_path": "/ws/a/Cargo.toml",
                "metadata": { "ros-env": { "interfaces": ["std_msgs", "geometry_msgs"] } },
            },
            {
                "id": "b", "name": "b", "manifest_path": "/ws/b/Cargo.toml",
                "metadata": { "ros-env": { "interfaces": ["std_msgs"] } },
            },
            { "id": "c", "name": "c", "manifest_path": "/ws/c/Cargo.toml" },
        ],
        "workspace_members": ["a", "b", "c"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "metadata": { "ros-env": { "interfaces": ["sensor_msgs"] } },
    }));

    let workspace =
        WorkspaceRequests::from_metadata(&metadata, false, &WorkspaceScope::AllMembers).unwrap();
    assert_eq!(
        format!("{:?}", workspace.requests()),
        "InterfaceRequests { required: {\"geometry_msgs\": {\"a\"}, \
         \"sensor_msgs\": {\"the workspace\"}, \"std_msgs\": {\"a\", \"b\"}}, optional: {} }"
    );
    assert_eq!(workspace.workspace_root(), Path::new("/ws"));
    assert_eq!(
        workspace.local_manifests(),
        [
            PathBuf::from("/ws/a/Cargo.toml"),
            PathBuf::from("/ws/b/Cargo.toml"),
            PathBuf::from("/ws/c/Cargo.toml"),
        ]
    );

    // A workspace that declares nothing has no requests, so it is not opted in.
    let undeclared = parse_metadata(json!({
        "packages": [{ "id": "c", "name": "c", "manifest_path": "/ws/c/Cargo.toml" }],
        "workspace_members": ["c"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
    }));
    assert!(
        !WorkspaceRequests::from_metadata(&undeclared, false, &WorkspaceScope::AllMembers)
            .unwrap()
            .declares()
    );
}

#[test]
fn extract_adds_dev_interfaces_of_the_workspace_and_members_only_for_tests() {
    let dev_dependency = |features: &[&str], kind: Option<&str>| json!([{ "name": "ros-env", "kind": kind, "features": features }]);
    let metadata = |member: serde_json::Value| {
        parse_metadata(json!({
            "packages": [
                member,
                // Only dev-interfaces still opts in.
                { "id": "b", "name": "b", "manifest_path": "/ws/b/Cargo.toml",
                  "metadata": { "ros-env": { "dev-interfaces": ["test_msgs"] } },
                  "dependencies": dev_dependency(&["dev-interfaces"], Some("dev")) },
            ],
            "workspace_members": ["a", "b"],
            "workspace_root": "/ws", "target_directory": "/ws/target",
            "metadata": { "ros-env": { "dev-interfaces": ["example_interfaces"] } },
        }))
    };
    let member = |dependencies: serde_json::Value| {
        json!({
            "id": "a", "name": "a", "manifest_path": "/ws/a/Cargo.toml",
            "metadata": { "ros-env": {
                "interfaces": ["std_msgs"], "dev-interfaces": ["test_msgs"],
            } },
            "dependencies": dependencies,
        })
    };
    let wired = metadata(member(dev_dependency(&["dev-interfaces"], Some("dev"))));

    let workspace =
        WorkspaceRequests::from_metadata(&wired, false, &WorkspaceScope::AllMembers).unwrap();
    assert!(workspace.declares());
    assert_eq!(
        format!("{:?}", workspace.requests()),
        "InterfaceRequests { required: {\"std_msgs\": {\"a\"}}, optional: {} }"
    );
    let workspace =
        WorkspaceRequests::from_metadata(&wired, true, &WorkspaceScope::AllMembers).unwrap();
    assert_eq!(
        format!("{:?}", workspace.requests()),
        "InterfaceRequests { required: {\"example_interfaces\": {\"the workspace\"}, \
         \"std_msgs\": {\"a\"}, \"test_msgs\": {\"a\", \"b\"}}, optional: {} }"
    );

    // Without the feature in `[dev-dependencies]`, the dev-interfaces would never be
    // included, and on a normal dependency they would be included in every build.
    for dependencies in [
        json!([]),
        dev_dependency(&[], Some("dev")),
        dev_dependency(&["dev-interfaces"], None),
    ] {
        let err = WorkspaceRequests::from_metadata(
            &metadata(member(dependencies)),
            false,
            &WorkspaceScope::AllMembers,
        )
        .err()
        .expect("dev-interfaces without the feature");
        assert!(
            err.contains("`a` declares `dev-interfaces`") && err.contains("[dev-dependencies]"),
            "got: {err}"
        );
    }

    let invalid = metadata(json!({
        "id": "a", "name": "a", "manifest_path": "/ws/a/Cargo.toml",
        "metadata": { "ros-env": { "dev-interfaces": ["test-msgs"] } },
        "dependencies": dev_dependency(&["dev-interfaces"], Some("dev")),
    }));
    let err = WorkspaceRequests::from_metadata(&invalid, false, &WorkspaceScope::AllMembers)
        .err()
        .expect("invalid name");
    assert!(
        err.contains("`dev-interfaces`") && err.contains("`test_msgs`"),
        "got: {err}"
    );
}

#[test]
fn extract_rejects_unknown_metadata_keys_and_invalid_names() {
    let declaring = |ros_env: serde_json::Value| {
        parse_metadata(json!({
            "packages": [{
                "id": "a", "name": "a", "manifest_path": "/ws/a/Cargo.toml",
                "metadata": { "ros-env": ros_env },
            }],
            "workspace_members": ["a"],
            "workspace_root": "/ws", "target_directory": "/ws/target",
        }))
    };

    let err = WorkspaceRequests::from_metadata(
        &declaring(json!({ "interface": ["std_msgs"] })),
        false,
        &WorkspaceScope::AllMembers,
    )
    .err()
    .expect("typo should be rejected");
    assert!(err.contains("unknown field `interface`"), "got: {err}");
    assert!(err.contains("in `a`"), "got: {err}");

    let err = WorkspaceRequests::from_metadata(
        &declaring(json!({ "interfaces": ["std-msgs"] })),
        false,
        &WorkspaceScope::AllMembers,
    )
    .err()
    .expect("invalid name should be rejected");
    assert!(err.contains("Did you mean `std_msgs`?"), "got: {err}");

    // The marker generated interface crates carry is allowed.
    assert!(
        WorkspaceRequests::from_metadata(
            &declaring(json!({ "include": true })),
            false,
            &WorkspaceScope::AllMembers
        )
        .is_ok()
    );
}

#[test]
fn dependency_declarations_follow_the_graph_to_this_ros_env() {
    let registry = "registry+https://github.com/rust-lang/crates.io-index";
    let manifests = parse_metadata(json!({
        "packages": [{
            "id": "app", "name": "app", "manifest_path": "/ws/app/Cargo.toml",
            "metadata": declares(&["std_msgs"]),
        }],
        "workspace_members": ["app"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
    }));
    let graph = parse_metadata(json!({
        "packages": [
            {
                "id": "app", "name": "app", "manifest_path": "/ws/app/Cargo.toml",
                "metadata": declares(&["std_msgs"]),
            },
            // A registry dependency declaring what it uses, plus a key from a newer ros-env.
            {
                "id": "rclrs", "name": "rclrs", "manifest_path": "/reg/rclrs/Cargo.toml",
                "source": registry,
                "metadata": { "ros-env": { "interfaces": ["rcl_interfaces"], "future-key": 1 } },
            },
            // A path dependency, whose manifest can change.
            {
                "id": "helper", "name": "helper", "manifest_path": "/libs/helper/Cargo.toml",
                "metadata": declares(&["geometry_msgs"]),
            },
            // Does not depend on ros-env.
            {
                "id": "unrelated", "name": "unrelated", "manifest_path": "/reg/u/Cargo.toml",
                "source": registry, "metadata": declares(&["nav_msgs"]),
            },
            // Only a dev-dependency, not built by `cargo build`.
            {
                "id": "test_helper", "name": "test_helper", "manifest_path": "/reg/t/Cargo.toml",
                "source": registry, "metadata": declares(&["test_msgs"]),
            },
            // Depends on a semver-incompatible ros-env, which selects for itself.
            {
                "id": "old_lib", "name": "old_lib", "manifest_path": "/reg/o/Cargo.toml",
                "source": registry, "metadata": declares(&["old_msgs"]),
            },
            { "id": "ros-env", "name": "ros-env", "manifest_path": "/reg/ros-env/Cargo.toml" },
            { "id": "ros-env-old", "name": "ros-env", "manifest_path": "/reg/old/Cargo.toml" },
        ],
        "workspace_members": ["app"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "resolve": { "nodes": [
            { "id": "app", "deps": [
                { "pkg": "ros-env", "dep_kinds": [{ "kind": null }] },
                { "pkg": "rclrs", "dep_kinds": [{ "kind": null }] },
                { "pkg": "helper", "dep_kinds": [{ "kind": null }] },
                { "pkg": "unrelated", "dep_kinds": [{ "kind": null }] },
                { "pkg": "test_helper", "dep_kinds": [{ "kind": "dev" }] },
                { "pkg": "old_lib", "dep_kinds": [{ "kind": null }] },
            ] },
            { "id": "rclrs", "deps": [{ "pkg": "ros-env", "dep_kinds": [{ "kind": null }] }] },
            { "id": "helper", "deps": [{ "pkg": "rclrs", "dep_kinds": [{ "kind": null }] }] },
            { "id": "unrelated", "deps": [] },
            { "id": "test_helper", "deps": [{ "pkg": "ros-env", "dep_kinds": [{ "kind": null }] }] },
            { "id": "old_lib", "deps": [{ "pkg": "ros-env-old", "dep_kinds": [{ "kind": null }] }] },
            { "id": "ros-env", "deps": [] },
            { "id": "ros-env-old", "deps": [] },
        ] },
    }));

    let mut workspace =
        WorkspaceRequests::from_metadata(&manifests, false, &WorkspaceScope::AllMembers).unwrap();
    let warnings = workspace
        .add_dependency_requests(&graph, &graph, "ros-env")
        .unwrap();

    assert_eq!(
        format!("{:?}", workspace.requests()),
        "InterfaceRequests { required: {\"geometry_msgs\": {\"helper\"}, \
         \"rcl_interfaces\": {\"rclrs\"}, \"std_msgs\": {\"app\"}}, optional: {} }"
    );
    assert_eq!(
        workspace.local_manifests(),
        [
            PathBuf::from("/ws/app/Cargo.toml"),
            PathBuf::from("/libs/helper/Cargo.toml"),
        ]
    );
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("`future-key`") && warnings[0].contains("in `rclrs`"),
        "{warnings:?}"
    );
}

#[test]
fn dependency_declarations_only_built_with_features_are_optional() {
    let manifests = parse_metadata(json!({
        "packages": [{
            "id": "app", "name": "app", "manifest_path": "/ws/app/Cargo.toml",
            "metadata": declares(&["std_msgs"]),
        }],
        "workspace_members": ["app"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
    }));
    let packages = json!([
        { "id": "app", "name": "app", "manifest_path": "/ws/app/Cargo.toml",
          "metadata": declares(&["std_msgs"]) },
        // Always built, but only uses ros-env behind one of its own features.
        { "id": "viz", "name": "viz", "manifest_path": "/reg/viz/Cargo.toml",
          "source": "registry", "metadata": declares(&["visualization_msgs"]) },
        // An optional dependency of `app`, off by default.
        { "id": "nav", "name": "nav", "manifest_path": "/reg/nav/Cargo.toml",
          "source": "registry", "metadata": declares(&["nav_msgs", "std_msgs"]) },
        { "id": "ros-env", "name": "ros-env", "manifest_path": "/reg/ros-env/Cargo.toml" },
    ]);
    let edge = |pkg: &str| json!({ "pkg": pkg, "dep_kinds": [{ "kind": null }] });
    let default_graph = parse_metadata(json!({
        "packages": packages,
        "workspace_members": ["app"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "resolve": { "nodes": [
            { "id": "app", "deps": [edge("ros-env"), edge("viz")] },
            { "id": "viz", "deps": [] },
            { "id": "ros-env", "deps": [] },
        ] },
    }));
    let all_features_graph = parse_metadata(json!({
        "packages": packages,
        "workspace_members": ["app"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "resolve": { "nodes": [
            { "id": "app", "deps": [edge("ros-env"), edge("viz"), edge("nav")] },
            { "id": "viz", "deps": [edge("ros-env")] },
            { "id": "nav", "deps": [edge("ros-env")] },
            { "id": "ros-env", "deps": [] },
        ] },
    }));

    let mut workspace =
        WorkspaceRequests::from_metadata(&manifests, false, &WorkspaceScope::AllMembers).unwrap();
    workspace
        .add_dependency_requests(&default_graph, &all_features_graph, "ros-env")
        .unwrap();
    assert_eq!(
        format!("{:?}", workspace.requests()),
        "InterfaceRequests { required: {\"std_msgs\": {\"app\", \"nav\"}}, \
         optional: {\"nav_msgs\": {\"nav\"}, \"visualization_msgs\": {\"viz\"}} }"
    );

    // When ros-env itself is behind a feature, nothing the dependencies declare is
    // required.
    let default_graph = parse_metadata(json!({
        "packages": packages,
        "workspace_members": ["app"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "resolve": { "nodes": [{ "id": "app", "deps": [edge("viz")] }, { "id": "viz", "deps": [] }] },
    }));
    let mut workspace =
        WorkspaceRequests::from_metadata(&manifests, false, &WorkspaceScope::AllMembers).unwrap();
    workspace
        .add_dependency_requests(&default_graph, &all_features_graph, "ros-env")
        .unwrap();
    assert_eq!(
        format!("{:?}", workspace.requests()),
        "InterfaceRequests { required: {\"std_msgs\": {\"app\", \"nav\"}}, \
         optional: {\"nav_msgs\": {\"nav\"}, \"visualization_msgs\": {\"viz\"}} }"
    );
}

#[test]
fn dev_dependency_declarations_count_only_when_building_tests() {
    let edge =
        |pkg: &str, kind: Option<&str>| json!({ "pkg": pkg, "dep_kinds": [{ "kind": kind }] });
    let graph = parse_metadata(json!({
        "packages": [
            { "id": "app", "name": "app", "manifest_path": "/ws/app/Cargo.toml",
              "metadata": declares(&["std_msgs"]) },
            // A test helper, whose own dev-interfaces are for its own tests only.
            { "id": "helper", "name": "helper", "manifest_path": "/reg/helper/Cargo.toml",
              "source": "registry",
              "metadata": { "ros-env": {
                  "interfaces": ["test_msgs"], "dev-interfaces": ["not-a-module"],
              } } },
            // A dev-dependency of a dependency is never built for the workspace.
            { "id": "lib", "name": "lib", "manifest_path": "/reg/lib/Cargo.toml",
              "source": "registry", "metadata": declares(&["std_msgs"]) },
            { "id": "lib_tests", "name": "lib_tests", "manifest_path": "/reg/lt/Cargo.toml",
              "source": "registry", "metadata": declares(&["nav_msgs"]) },
            { "id": "ros-env", "name": "ros-env", "manifest_path": "/reg/ros-env/Cargo.toml" },
        ],
        "workspace_members": ["app"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "resolve": { "nodes": [
            { "id": "app", "deps": [
                edge("ros-env", None), edge("lib", None), edge("helper", Some("dev")),
            ] },
            { "id": "helper", "deps": [edge("ros-env", None)] },
            { "id": "lib", "deps": [edge("ros-env", None), edge("lib_tests", Some("dev"))] },
            { "id": "lib_tests", "deps": [edge("ros-env", None)] },
            { "id": "ros-env", "deps": [] },
        ] },
    }));

    let requests = |include_dev_interfaces: bool| {
        let mut workspace = WorkspaceRequests::from_metadata(
            &graph,
            include_dev_interfaces,
            &WorkspaceScope::AllMembers,
        )
        .unwrap();
        let warnings = workspace
            .add_dependency_requests(&graph, &graph, "ros-env")
            .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        format!("{:?}", workspace.requests())
    };
    assert_eq!(
        requests(false),
        "InterfaceRequests { required: {\"std_msgs\": {\"app\", \"lib\"}}, optional: {} }"
    );
    assert_eq!(
        requests(true),
        "InterfaceRequests { required: {\"std_msgs\": {\"app\", \"lib\"}, \
         \"test_msgs\": {\"helper\"}}, optional: {} }"
    );
}

#[test]
fn workspace_scope_parses_ros_env_packages() {
    assert!(WorkspaceScope::parse_packages(" \n").is_none());
    let Some(Ok(WorkspaceScope::Packages(names))) = WorkspaceScope::parse_packages("a, b\tb")
    else {
        panic!("expected packages");
    };
    assert_eq!(names.into_iter().collect::<Vec<_>>(), ["a", "b"]);
    let err = WorkspaceScope::parse_packages(",").unwrap().err().unwrap();
    assert!(err.contains("names no workspace packages"), "got: {err}");
}

#[test]
fn members_out_of_scope_make_optional_requests() {
    let metadata = parse_metadata(json!({
        "packages": [
            { "id": "a", "name": "a", "manifest_path": "/ws/a/Cargo.toml",
              "metadata": declares(&["std_msgs"]) },
            { "id": "b", "name": "b", "manifest_path": "/ws/b/Cargo.toml",
              "metadata": declares(&["nav_msgs"]) },
        ],
        "workspace_members": ["a", "b"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "metadata": declares(&["sensor_msgs"]),
    }));
    let requests = |scope: WorkspaceScope| {
        let workspace = WorkspaceRequests::from_metadata(&metadata, false, &scope).unwrap();
        (
            format!("{:?}", workspace.requests()),
            workspace.resolve_error_notes(),
        )
    };
    let packages = |names: &[&str]| {
        WorkspaceScope::Packages(names.iter().map(|name| name.to_string()).collect())
    };

    // The workspace's own declarations stay required.
    let (scoped_to_a, notes) = requests(packages(&["a"]));
    assert_eq!(
        scoped_to_a,
        "InterfaceRequests { required: {\"sensor_msgs\": {\"the workspace\"}, \
         \"std_msgs\": {\"a\"}}, optional: {\"nav_msgs\": {\"b\"}} }"
    );
    assert!(notes.is_empty(), "{notes}");
    assert_eq!(
        requests(WorkspaceScope::MemberDir("/ws/b".into())).0,
        "InterfaceRequests { required: {\"nav_msgs\": {\"b\"}, \
         \"sensor_msgs\": {\"the workspace\"}}, optional: {\"std_msgs\": {\"a\"}} }"
    );

    let everything = "InterfaceRequests { required: {\"nav_msgs\": {\"b\"}, \
                      \"sensor_msgs\": {\"the workspace\"}, \"std_msgs\": {\"a\"}}, \
                      optional: {} }";
    let (all_members, notes) = requests(WorkspaceScope::AllMembers);
    assert_eq!(all_members, everything);
    assert!(notes.contains("ROS_ENV_PACKAGES=<pkg>"), "{notes}");
    assert_eq!(requests(packages(&["a", "b"])).0, everything);
    assert_eq!(
        requests(WorkspaceScope::MemberDir("/ws".into())).0,
        everything
    );

    let err = WorkspaceRequests::from_metadata(&metadata, false, &packages(&["a", "c"]))
        .err()
        .expect("c is not a member");
    assert!(
        err.contains("names c, which are not members") && err.contains("members are a, b"),
        "got: {err}"
    );

    // Until the workspace declares something, `ROS_ENV_PACKAGES` has no effect at all.
    let undeclared = parse_metadata(json!({
        "packages": [{ "id": "a", "name": "a", "manifest_path": "/ws/a/Cargo.toml" }],
        "workspace_members": ["a"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
    }));
    let workspace =
        WorkspaceRequests::from_metadata(&undeclared, false, &packages(&["c"])).unwrap();
    assert!(!workspace.declares());
}

#[test]
fn members_out_of_scope_are_required_as_dependencies_of_members_in_scope() {
    let edge = |pkg: &str| json!({ "pkg": pkg, "dep_kinds": [{ "kind": null }] });
    let graph = parse_metadata(json!({
        "packages": [
            { "id": "app", "name": "app", "manifest_path": "/ws/app/Cargo.toml",
              "metadata": declares(&["std_msgs"]) },
            { "id": "lib", "name": "lib", "manifest_path": "/ws/lib/Cargo.toml",
              "metadata": declares(&["geometry_msgs"]) },
            { "id": "tool", "name": "tool", "manifest_path": "/ws/tool/Cargo.toml",
              "metadata": declares(&["nav_msgs"]) },
            { "id": "ros-env", "name": "ros-env", "manifest_path": "/reg/ros-env/Cargo.toml" },
        ],
        "workspace_members": ["app", "lib", "tool"],
        "workspace_root": "/ws", "target_directory": "/ws/target",
        "resolve": { "nodes": [
            { "id": "app", "deps": [edge("ros-env"), edge("lib")] },
            { "id": "lib", "deps": [edge("ros-env")] },
            { "id": "tool", "deps": [edge("ros-env")] },
            { "id": "ros-env", "deps": [] },
        ] },
    }));

    let scope = WorkspaceScope::Packages(["app".to_owned()].into());
    let mut workspace = WorkspaceRequests::from_metadata(&graph, false, &scope).unwrap();
    workspace
        .add_dependency_requests(&graph, &graph, "ros-env")
        .unwrap();
    assert_eq!(
        format!("{:?}", workspace.requests()),
        "InterfaceRequests { required: {\"geometry_msgs\": {\"lib\"}, \
         \"std_msgs\": {\"app\"}}, optional: {\"nav_msgs\": {\"tool\"}} }"
    );
}

#[test]
fn out_dir_old_layout_finds_workspace_root() {
    let tmp = TempDir::new("old-layout");
    let ws = tmp.path().join("ws");
    write_file(&ws.join("Cargo.toml"), "[workspace]\n");
    let out_dir = ws.join("target/debug/build/ros-env-abcdef123456/out");
    fs::create_dir_all(&out_dir).unwrap();

    assert_eq!(ConsumerWorkspace::root_from_out_dir(&out_dir), Some(ws));
}

#[test]
fn out_dir_target_triple_layout_finds_workspace_root() {
    let tmp = TempDir::new("triple-layout");
    let ws = tmp.path().join("ws");
    write_file(&ws.join("Cargo.toml"), "[workspace]\n");
    let out_dir = ws.join("target/x86_64-unknown-linux-gnu/release/build/ros-env-abcdef/out");
    fs::create_dir_all(&out_dir).unwrap();

    assert_eq!(ConsumerWorkspace::root_from_out_dir(&out_dir), Some(ws));
}

#[test]
fn out_dir_new_build_dir_layout_finds_workspace_root() {
    let tmp = TempDir::new("new-layout");
    let ws = tmp.path().join("ws");
    write_file(&ws.join("Cargo.toml"), "[workspace]\n");
    let out_dir = ws.join("target/debug/build/ros-env/abcdef123456/out");
    fs::create_dir_all(&out_dir).unwrap();

    assert_eq!(ConsumerWorkspace::root_from_out_dir(&out_dir), Some(ws));
}

#[test]
fn out_dir_inside_directory_named_build_finds_workspace_root() {
    let tmp = TempDir::new("ws-named-build");
    let ws = tmp.path().join("build/my_ws");
    write_file(&ws.join("Cargo.toml"), "[workspace]\n");
    let out_dir = ws.join("target/debug/build/ros-env-abcdef/out");
    fs::create_dir_all(&out_dir).unwrap();

    assert_eq!(ConsumerWorkspace::root_from_out_dir(&out_dir), Some(ws));
}

#[test]
fn out_dir_without_out_leaf_or_without_manifest_returns_none() {
    let tmp = TempDir::new("no-manifest");
    let not_out = tmp.path().join("target/debug/build/ros-env-abc/not_out");
    fs::create_dir_all(&not_out).unwrap();
    assert_eq!(ConsumerWorkspace::root_from_out_dir(&not_out), None);

    let external = tmp.path().join("external/debug/build/ros-env-abc/out");
    fs::create_dir_all(&external).unwrap();
    assert_eq!(ConsumerWorkspace::root_from_out_dir(&external), None);
}

#[test]
fn out_dir_does_not_walk_past_target_dir_into_unrelated_ancestor_manifest() {
    let tmp = TempDir::new("bounded-walk");
    let outer = tmp.path().join("outer");
    write_file(&outer.join("Cargo.toml"), "key =\n");
    let deep_target_out = outer.join("mid/tgt/debug/build/ros-env-abc/out");
    fs::create_dir_all(&deep_target_out).unwrap();

    // Must not walk past `mid/tgt` up to `outer/Cargo.toml`.
    assert_eq!(ConsumerWorkspace::root_from_out_dir(&deep_target_out), None);

    // Custom in-tree target dir with CACHEDIR.TAG directly under workspace IS recognized.
    let ws = tmp.path().join("custom_ws");
    write_file(&ws.join("Cargo.toml"), "[workspace]\n");
    write_file(
        &ws.join("custom_build/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    let custom_out = ws.join("custom_build/debug/build/ros-env-abc/out");
    fs::create_dir_all(&custom_out).unwrap();
    assert_eq!(ConsumerWorkspace::root_from_out_dir(&custom_out), Some(ws));
}

#[test]
fn locate_workspace_rejects_relative_and_missing_override() {
    let err = ConsumerWorkspace::locate_from(Some(OsStr::new(".")), None).unwrap_err();
    assert!(err.contains("relative"), "got: {err}");

    let tmp = TempDir::new("missing-toml");
    let err = ConsumerWorkspace::locate_from(Some(tmp.path().as_os_str()), None).unwrap_err();
    assert!(err.contains("Cargo.toml"), "got: {err}");
}

#[test]
fn locate_workspace_returns_none_when_out_dir_outside_workspace() {
    let tmp = TempDir::new("unknown-out");
    let external = tmp.path().join("isolated/debug/build/ros-env-123/out");
    fs::create_dir_all(&external).unwrap();

    let loc = ConsumerWorkspace::locate_from(None, Some(&external)).unwrap();
    assert!(loc.is_none());
}

#[test]
fn builds_into_prefers_build_directory_over_target_directory() {
    let tmp = TempDir::new("builds-into");
    let ws = tmp.path().join("ws");
    let out_dir = ws.join("target/debug/build/ros-env-abc/out");
    let build_dir_out = ws.join("build-dir/debug/build/ros-env-abc/out");

    let metadata = |build_directory: Option<PathBuf>| {
        parse_metadata(json!({
            "packages": [],
            "workspace_members": [],
            "workspace_root": ws,
            "target_directory": ws.join("target"),
            "build_directory": build_directory,
        }))
    };

    assert!(metadata(None).builds_into(&out_dir));
    assert!(!metadata(None).builds_into(&tmp.path().join("elsewhere/out")));

    let separate = metadata(Some(ws.join("build-dir")));
    assert!(separate.builds_into(&build_dir_out));
    assert!(!separate.builds_into(&out_dir));
}
