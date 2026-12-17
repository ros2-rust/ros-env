//! The consumer binary that `tests/ros_e2e.rs` builds against a real ROS 2 installation.
//! It is not part of any crate in this repository. The test copies it into a scratch
//! project that depends on `ros-env`.
//!
//! It exercises real msg, srv and action types and calls into both
//! `lib*__rosidl_generator_c.so` (`Default::default`, init) and
//! `lib*__rosidl_typesupport_c.so` (`RmwMessage::get_type_support`).

use rosidl_runtime_rs::RmwMessage;

fn main() {
    // A message through its idiomatic type, which is plain Rust.
    let mut msg = ros_env::example_interfaces::msg::String::default();
    msg.data = "hello ros-env".to_owned();
    assert_eq!(msg.data, "hello ros-env");

    // The same message through its RMW type, whose `default()` runs the C init function.
    let msg_rmw = ros_env::example_interfaces::msg::rmw::String::default();
    assert_eq!(msg_rmw.data.to_string(), "");

    // The type support comes from the package's typesupport library, so this only links
    // and runs if that library is found.
    assert!(!ros_env::example_interfaces::msg::rmw::String::get_type_support().is_null());

    // A service request, in both its idiomatic and its RMW type.
    let req = ros_env::example_interfaces::srv::AddTwoInts_Request { a: 2, b: 3 };
    assert_eq!(req.a + req.b, 5);

    let _req_rmw = ros_env::example_interfaces::srv::rmw::AddTwoInts_Request::default();

    assert!(
        !ros_env::example_interfaces::srv::rmw::AddTwoInts_Request::get_type_support().is_null()
    );

    // An action goal.
    let goal = ros_env::example_interfaces::action::Fibonacci_Goal { order: 7 };
    assert_eq!(goal.order, 7);

    // Types from `action_msgs`, `builtin_interfaces` and `unique_identifier_msgs`, which
    // are only included because `example_interfaces` depends on them.
    let _goal_info = ros_env::action_msgs::msg::rmw::GoalInfo::default();
    assert!(!ros_env::action_msgs::msg::rmw::GoalInfo::get_type_support().is_null());
    let _time = ros_env::builtin_interfaces::msg::Time { sec: 1, nanosec: 2 };
    let _uuid = ros_env::unique_identifier_msgs::msg::UUID::default();
}

// Only the tests use `test_msgs`, so the `cargo run` that selects just
// `example_interfaces` does not need it.
#[cfg(test)]
mod tests {
    use rosidl_runtime_rs::RmwMessage;

    #[test]
    fn test_msgs_links_and_runs() {
        let rmw = ros_env::test_msgs::msg::rmw::BasicTypes::default();
        assert_eq!(rmw.int32_value, 0);

        assert!(!ros_env::test_msgs::msg::rmw::BasicTypes::get_type_support().is_null());
    }
}
