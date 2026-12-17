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

use crate::codegen::{render_interfaces, write_if_changed};
use crate::interfaces::{InterfaceRegistry, InterfaceSelection, SelectedInterface};
use common::{TempDir, write_file, write_generated_manifest};
use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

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
