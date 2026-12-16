//! Unit tests for the build script modules, compiled in directly with `#[path]`.

#[path = "../build/codegen.rs"]
mod codegen;
#[path = "../build/interfaces.rs"]
mod interfaces;

use crate::codegen::{render_interfaces, write_if_changed};
use crate::interfaces::{InterfaceSelection, SelectedInterface};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

/// Keeps the directories of tests running in parallel in one process apart.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh directory under the system temp directory, removed on drop.
struct TempDir {
    /// Removed with everything in it when the `TempDir` drops.
    path: PathBuf,
}

impl TempDir {
    /// Create an empty directory named after `label`, the process id and a counter.
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("ros-env-unit-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    /// Return the directory, which exists until `self` drops.
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Write `content` to `path`, creating its parent directories first.
fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write file");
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
