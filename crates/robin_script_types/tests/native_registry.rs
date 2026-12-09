//! The shipping native registry must not expose harness-only natives.

use robin_script_types::natives::{
    NativeFn, native_definition_by_index, native_definition_by_name,
};

#[test]
fn harness_mark_mission_won_is_absent_from_the_shipping_registry() {
    // `HarnessMarkMissionWon` lets a script win its mission. It exists as a
    // `NativeFn` variant for the engine's unit tests, but this test target
    // compiles the library without `cfg(test)`, so it sees exactly the
    // registry a mission is admitted against.
    assert!(native_definition_by_name("HarnessMarkMissionWon").is_none());
    assert!(native_definition_by_index(NativeFn::HarnessMarkMissionWon as u32).is_none());
}
