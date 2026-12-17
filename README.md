# ros-env
Top-level Rust crate to include generated Rust code found in a sourced ROS 2 workspace.

## Usage
The [shape/msg/Plane](https://github.com/ros2/common_interfaces/blob/rolling/shape_msgs/msg/Plane.msg) message can be included with:
```rust
// Assuming the rust crate for `shape_msgs` is in the `AMENT_PREFIX_PATH`
use ros_env::shape_msgs::msg::Plane;
```

## Details
Any Rust crate found in the `AMENT_PREFIX_PATH` environment variable, that has opted in, will be `include!()`d.

To opt in, the crate must have the following metadata present in the Cargo.toml
```toml
[package.metadata.ros-env]
include = true
```

By default, crates generated from `rosidl_generator_rs` opt in.

A crate that cannot be included is left out with a cargo warning that says why, for
instance because its `Cargo.toml` cannot be parsed or because a package it needs is not
installed.

`ros-env` is rebuilt when a selected crate changes, when `AMENT_PREFIX_PATH` changes, and when
a generated interface package is installed into a prefix that is already on
`AMENT_PREFIX_PATH`, which is common with `colcon build --merge-install`. It finds the latter
through the ament resource index rather than by watching all of `share/`.

## Declaring interfaces in `Cargo.toml` (experimental)
A Cargo workspace can list the interface packages it uses instead of setting
`ROS_ENV_INTERFACES`, either for one package:

```toml
[package.metadata.ros-env]
interfaces = ["std_msgs", "sensor_msgs"]
```

or for every member of a workspace:

```toml
[workspace.metadata.ros-env]
interfaces = ["std_msgs", "sensor_msgs"]
```

`ros-env` reads these through `cargo metadata`. It finds the workspace from the directory
Cargo builds into, `target/` next to the workspace's `Cargo.toml`, so a plain `cargo build`
needs no configuration. With a target directory elsewhere, a global `CARGO_TARGET_DIR` or
`--target-dir` for instance, it cannot tell which workspace is being built and includes every
package, with a warning. Name the workspace's directory in `CARGO_WORKSPACE_DIR` for those
builds. Cargo can set it for you from the `.cargo/config.toml` next to your workspace's
`Cargo.toml`:

```toml
[env]
CARGO_WORKSPACE_DIR = { value = "", relative = true }
```

Several workspaces sharing one target directory all get the selection of the workspace that
owns it, unless each sets `CARGO_WORKSPACE_DIR`. They also share one build of `ros-env`, so
with `CARGO_WORKSPACE_DIR` set it is rebuilt each time the build switches workspace.

Only the declared packages and the packages they depend on are included, and a declared
package that is not installed fails the build. Selection is opt-in: a workspace that declares
nothing keeps including every package.

Libraries that use `ros-env` should declare the interfaces they use in the same way. Once a
workspace declares anything, the declarations of its dependencies are added to its own, so it
only has to list what it uses directly. Only dependencies built by `cargo build` count, not
dev-dependencies, and only those that use the same `ros-env` as the workspace. A key in a
dependency's declaration that this `ros-env` does not know, because the dependency was written
for a newer one, is ignored with a warning rather than failing the build.

`ros-env` cannot see which features a build enables, so what a dependency declares is only
required when the dependency is built with default features. A dependency that is built only
when some non-default feature is enabled makes its declarations optional: they are included
when installed and skipped with a warning when not. Cargo only shows the warnings of a
`ros-env` from a registry with `cargo build -vv`, so a skipped interface that the build turns
out to need usually shows up as an error such as ``could not find `nav_msgs` in `ros_env` ``.

### Workspaces with several members
Cargo does not tell `ros-env` which packages it builds, so a build of one member also
requires what the other members declare, and an interface only another member uses can fail
it. Name the members a build is for in `ROS_ENV_PACKAGES`, a comma or whitespace separated
list, to make what the other members declare optional:

```
ROS_ENV_PACKAGES=my_node cargo build -p my_node
```

A `CARGO_WORKSPACE_DIR` naming the directory of a member, set from the member's own
`.cargo/config.toml` for instance, scopes the build to that member the same way, unless
`ROS_ENV_PACKAGES` is set. What `[workspace.metadata.ros-env]` declares is always required,
and so is what a member declares when a member in scope depends on it.

### Interfaces for tests only
Interfaces that only tests, examples or benchmarks use go in `dev-interfaces`, together with
the `dev-interfaces` feature of `ros-env` in `[dev-dependencies]`:

```toml
[dependencies]
ros-env = "0.3"

[dev-dependencies]
ros-env = { version = "0.3", features = ["dev-interfaces"] }

[package.metadata.ros-env]
interfaces = ["std_msgs"]
dev-interfaces = ["test_msgs"]
```

Cargo enables the feature when it builds tests, so `cargo test` includes `test_msgs` and
`cargo build` does not. What the dev-dependencies of workspace members declare also counts in
those builds. The `dev-interfaces` of dependencies are never included. A virtual workspace
needs `resolver = "2"` or later under `[workspace]`, because the default resolver 1 enables
the features of dev-dependencies in every build.

### Offline builds
To add what dependencies declare, `ros-env` reads the workspace's dependency graph with
`cargo metadata`. That needs the manifest of every package in the graph, dev-dependencies and
dependencies behind non-default features included, even the ones `cargo build` does not
download. `ros-env` reads the graph offline first and only downloads what is missing when
that fails. It never changes `Cargo.lock`.

Build scripts do not see Cargo's command line, so `--offline`, `--frozen` and
`--config net.offline=true` do not reach `ros-env`. To build without network access, run
`cargo fetch` beforehand, which downloads every package in the graph, and then either set
`CARGO_NET_OFFLINE=true` or add this to the workspace's `.cargo/config.toml`:

```toml
[net]
offline = true
```

## Selecting interfaces with `ROS_ENV_INTERFACES`
Including every package on `AMENT_PREFIX_PATH` makes build times grow with the size of the
ROS installation. To include only what a build uses, name the interface packages in the
`ROS_ENV_INTERFACES` environment variable, as a comma or whitespace separated list:

```
ROS_ENV_INTERFACES=std_msgs,sensor_msgs
```

The packages these depend on are included too. A package that cannot be found, or that is
not a generated interface package, fails the build. `ROS_ENV_INTERFACES=*` includes
everything, like leaving it unset, except that the build stops if nothing at all can be
included.

It takes precedence over declarations in `Cargo.toml`, and also suits build systems other
than Cargo, which know their own dependency graph. With
Bazel's `rules_rust`, pass it alongside `AMENT_PREFIX_PATH`, for instance through the
`build_script_env` of a `crate.annotation` for `ros-env`. `rosidl_runtime_rs` needs
`ROS_DISTRO` in its own build script environment as well.

## Limitations
- The [include!()](https://doc.rust-lang.org/std/macro.include.html) macro is literal text inclusion. As such, depending 
  on the number of generated crates found in `AMENT_PREFIX_PATH`, the build times for this crate can be long.
- The dependencies of the included crates are not included. You cannot dynamically alter cargo dependencies through 
  anything other than features, and features need to be explicitly declared and enabled. As such, this crate must have 
  all expected dependencies itself (hence why this crate has a `serde` dependency for example).

## Troubleshooting
If a package you expect is missing from `ros_env`, `ros-env` left it out, for instance
because its manifest does not parse or a package it depends on is not installed. The build
warns about each package it leaves out, but Cargo only shows build script warnings for path
dependencies. Run `cargo build -vv` to see them. Declaring the interfaces you need in
`Cargo.toml`, or naming them in `ROS_ENV_INTERFACES`, turns this into an error that says
what is wrong.

## Development & Testing
Run the build script unit and integration tests without a ROS 2 installation using the shim
feature:

```bash
RUSTFLAGS='--cfg ros_distro="humble"' cargo test --features use_ros_shim --test build_unit --test integration
```

In a sourced ROS 2 environment, a plain `cargo test` runs them as well.

If `example_interfaces` and `test_msgs` are installed there too (such as
`ros-lyrical-example-interfaces` and `ros-lyrical-test-msgs`), you can also run the
end-to-end compile, link, and runtime FFI test against real generated crates:

```bash
cargo test --locked --test ros_e2e -- --ignored
```

It is left out of a plain `cargo test` because it builds a separate project from scratch,
once with every generated interface package on `AMENT_PREFIX_PATH`. That is slow with a
large workspace sourced, fails if any of those packages does not compile, and needs access
to crates.io.

## AI Policy
Generative tools are allowed in producing contributions to its projects, with some qualifications:

- Any contribution may consist, in whole or in part, of the output of one or more generative tools.
- Any use of generative tools in a contribution must be disclosed at the time of making the contribution.
- The disclosure must be recorded in a way that ensures it has the same or greater lifetime as the contribution itself.

For source code contributions, you should add a disclosure statement in the commit message for all commits where some portion of the source code was generated.

`Assisted-by: AGENT_NAME:MODEL_VERSION [TOOL1] [TOOL2]`

Provide a similar disclosure statement in the PR description.

See the projects [AI Policy](https://github.com/ros2-rust/ros2_rust/blob/main/docs/AI_POLICY.md) for more details.