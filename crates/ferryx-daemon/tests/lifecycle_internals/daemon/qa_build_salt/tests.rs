use super::*;

#[test]
fn build_salt_is_the_compile_time_value() {
    assert_eq!(build_salt(), option_env!("FERRYX_QA_BUILD_SALT"));
    assert_eq!(BUILD_SALT_ENV, "FERRYX_QA_BUILD_SALT");
}
