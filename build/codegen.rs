//! Renders the `interfaces.rs` that `src/lib.rs` includes, with one module per selected
//! interface package.

use super::interfaces::{InterfaceSelection, SelectedInterface};
use std::ffi::OsStr;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

/// Render the complete `$OUT_DIR/interfaces.rs` source file included by `src/lib.rs`.
///
/// `rosidl_generator_rs` installs each package's crate like this:
///
/// ```text
/// <prefix>/share/std_msgs/rust/
///     Cargo.toml       ROS deps as `*` requirements, e.g. builtin_interfaces
///     src/lib.rs       crate root, only used when compiled as its own crate
///     src/msg.rs       one file per interface kind (msg, srv, action)
///     src/msg/rmw.rs   the kind's RMW counterpart
/// ```
///
/// which this renders deterministically as cleanly indented Rust without invoking `rustfmt`.
pub(crate) fn render_interfaces(selection: &InterfaceSelection) -> Result<String, String> {
    let mut out = String::new();

    for (index, pkg) in selection.packages().iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        render_package_module(&mut out, pkg)?;
    }

    Ok(out)
}

/// Write `source` to `output_path` only if the existing contents differ.
pub(crate) fn write_if_changed(output_path: &Path, source: &str) -> Result<(), String> {
    if fs::read_to_string(output_path).ok().as_deref() == Some(source) {
        return Ok(());
    }

    fs::write(output_path, source)
        .map_err(|err| format!("failed to write `{}`: {err}", output_path.display()))
}

/// Append `pkg` as a `pub mod <package>` holding one module per interface kind it
/// installs.
fn render_package_module(out: &mut String, pkg: &SelectedInterface) -> Result<(), String> {
    let kind_sources = generated_kind_sources(&pkg.rust_dir.join("src"));

    writeln!(out, "#[allow(unused_imports, missing_docs)]").unwrap();
    writeln!(out, "pub mod {} {{", pkg.name).unwrap();

    for source_path in kind_sources {
        render_kind_module(out, &source_path, &pkg.dependencies)?;
    }

    writeln!(out, "}}").unwrap();
    Ok(())
}

/// List sorted `src/<kind>.rs` files (`action.rs`, `msg.rs`, `srv.rs`, ...).
fn generated_kind_sources(src_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(src_dir) else {
        return Vec::new();
    };

    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_generated_kind_source(path))
        .collect();
    paths.sort();
    paths
}

/// Accept `src/<kind>.rs`, rejecting non-`.rs` files and the two files that must not
/// become top-level kind modules (`lib.rs` and a top-level `rmw.rs`).
fn is_generated_kind_source(path: &Path) -> bool {
    if !path.is_file() || path.extension() != Some(OsStr::new("rs")) {
        return false;
    }

    !matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some("lib.rs" | "rmw.rs") | None
    )
}

/// Append the module for one interface kind, which `include!`s `source_path` and, in a
/// nested `rmw` module, its `<kind>/rmw.rs`. Fails when that `rmw.rs` is missing.
///
/// Both modules `use crate::<dependency>` for each of `dependencies`, so the paths the
/// generated code writes for separate crates resolve to the sibling package modules.
fn render_kind_module(
    out: &mut String,
    source_path: &Path,
    dependencies: &[String],
) -> Result<(), String> {
    let source_path = std::path::absolute(source_path).map_err(|err| {
        format!(
            "failed to resolve absolute path for `{}`: {err}",
            source_path.display()
        )
    })?;
    let module_name = source_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| {
            format!(
                "generated source `{}` has non-UTF-8 file stem",
                source_path.display()
            )
        })?;

    let rmw_path = source_path
        .parent()
        .expect("generated source file should have a parent directory")
        .join(module_name)
        .join("rmw.rs");

    if !rmw_path.is_file() {
        return Err(format!(
            "expected generated RMW source `{}` next to `{}`",
            rmw_path.display(),
            source_path.display()
        ));
    }

    let idiomatic = normalize_include_path(&source_path)?;
    let rmw = normalize_include_path(&rmw_path)?;

    writeln!(out, "    pub mod {module_name} {{").unwrap();
    for dep in dependencies {
        writeln!(out, "        use crate::{dep};").unwrap();
    }
    writeln!(out, "        include!({idiomatic:?});").unwrap();
    writeln!(out, "        pub mod rmw {{").unwrap();
    for dep in dependencies {
        writeln!(out, "            use crate::{dep};").unwrap();
    }
    writeln!(out, "            include!({rmw:?});").unwrap();
    writeln!(out, "        }}").unwrap();
    writeln!(out, "    }}").unwrap();

    Ok(())
}

/// Turn `path` into the string passed to `include!`, with `/` as the separator. Fails
/// when `path` is not valid UTF-8, since `include!` only takes a string literal.
fn normalize_include_path(path: &Path) -> Result<String, String> {
    let path_str = path.to_str().ok_or_else(|| {
        format!(
            "generated source path `{}` is not valid UTF-8 and cannot be passed to `include!`",
            path.display()
        )
    })?;
    Ok(path_str.replace('\\', "/"))
}
