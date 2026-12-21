package com.ferryx.mobile

private fun assertEq(actual: Any?, expected: Any?, label: String) {
    if (actual != expected) {
        throw AssertionError("$label failed: expected=<$expected> actual=<$actual>")
    }
}

private fun assertTrue(condition: Boolean, label: String) {
    if (!condition) throw AssertionError("$label failed")
}

fun main() {
    val sm = LiveUpdateStateMachine()
    assertEq(sm.current(), null, "initial state is null")
    assertTrue(!sm.shouldShowOngoing(sm.current()), "null not ongoing")

    // API 36 (Android 16): promoted notifications supported
    val running36 = sm.startOrUpdate(
        sessionId = "sess-1",
        phase = LiveUpdateStateMachine.Phase.RUNNING,
        title = "Running tests",
        progressPercent = 140,
        sdkInt = 36,
    )
    assertEq(running36.progressPercent, 100, "progress clamped to 100")
    assertTrue(running36.canPromote, "API 36 promotes RUNNING")
    assertTrue(sm.shouldShowOngoing(running36), "RUNNING is ongoing")

    // API 35: safe degradation (no promoted notification flag)
    val waiting35 = sm.startOrUpdate(
        sessionId = "sess-1",
        phase = LiveUpdateStateMachine.Phase.WAITING_DECISION,
        title = "Needs approval",
        progressPercent = -5,
        sdkInt = 35,
    )
    assertEq(waiting35.progressPercent, 0, "progress clamped to 0")
    assertTrue(!waiting35.canPromote, "API 35 degrades gracefully")
    assertTrue(sm.shouldShowOngoing(waiting35), "WAITING_DECISION is ongoing")

    // Completion turns off ongoing and promotion
    val completed = sm.startOrUpdate(
        sessionId = "sess-1",
        phase = LiveUpdateStateMachine.Phase.COMPLETED,
        title = "Done",
        progressPercent = 100,
        sdkInt = 36,
    )
    assertTrue(!completed.canPromote, "COMPLETED does not promote")
    assertTrue(!sm.shouldShowOngoing(completed), "COMPLETED not ongoing")

    // Wrong session dismiss is a no-op
    val ignored = sm.dismiss("other-session")
    assertEq(ignored?.phase, LiveUpdateStateMachine.Phase.COMPLETED, "mismatched dismiss ignored")

    // Matching session dismiss marks dismissed
    val dismissed = sm.dismiss("sess-1")
    assertEq(dismissed?.phase, LiveUpdateStateMachine.Phase.DISMISSED, "dismiss phase")
    assertTrue(dismissed?.dismissed == true, "dismissed flag true")
    assertTrue(!sm.shouldShowOngoing(dismissed), "DISMISSED not ongoing")

    println("LiveUpdateStateTest: PASS (6 checks)")
}
