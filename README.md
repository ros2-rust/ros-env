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

This also suits build systems other than Cargo, which know their own dependency graph. With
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
dependencies. Run `cargo build -vv` to see them. Naming the packages you need in
`ROS_ENV_INTERFACES` turns this into an error that says what is wrong.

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