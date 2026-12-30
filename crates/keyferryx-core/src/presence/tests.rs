use super::*;
use std::path::Path;

#[test]
fn scripted_outcomes_are_consumed_once_in_order() {
    // Given
    let presence = ScriptedPresence::new([
        Ok(PresenceMethod::Scripted),
        Err(PresenceError::Denied),
        Err(PresenceError::Timeout),
    ]);
    // When
    let outcomes: Vec<_> = (0..4)
        .map(|_| presence.confirm("approve", Duration::from_secs(1)))
        .collect();
    // Then
    assert_eq!(outcomes[0], Ok(PresenceMethod::Scripted));
    assert_eq!(outcomes[1], Err(PresenceError::Denied));
    assert_eq!(outcomes[2], Err(PresenceError::Timeout));
    assert!(matches!(outcomes[3], Err(PresenceError::Unavailable(_))));
}

#[test]
fn zero_timeout_does_not_start_os_authentication() {
    // Given
    let presence = OsPresence;
    // When
    let outcome = presence.confirm("approve", Duration::ZERO);
    // Then
    assert_eq!(outcome, Err(PresenceError::Timeout));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_is_unavailable_when_pkcheck_is_absent() {
    // Given
    let presence = OsPresence;
    // When
    let outcome = presence.confirm_with_pkcheck(
        Path::new("/keyferryx-nonexistent/pkcheck"),
        Duration::from_secs(1),
    );
    // Then
    assert!(matches!(outcome, Err(PresenceError::Unavailable(_))));
}

#[test]
fn helper_is_unavailable_when_executable_is_absent() {
    // Given
    let presence = HelperPresence::new(Path::new("/keyferryx-nonexistent/helper"));
    // When
    let outcome = presence.confirm("approve", Duration::from_secs(1));
    // Then
    assert!(matches!(outcome, Err(PresenceError::Unavailable(_))));
}
