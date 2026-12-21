package com.ferryx.mobile

/**
 * Pure-JVM state machine for Ferryx Android 16 Live Updates / ongoing session notifications.
 *
 * Manages transitions across [Phase.IDLE], [Phase.RUNNING], [Phase.WAITING_DECISION],
 * [Phase.COMPLETED], [Phase.FAILED], and [Phase.DISMISSED], with safe degradation on API 24-35.
 */
class LiveUpdateStateMachine {
    enum class Phase {
        IDLE,
        RUNNING,
        WAITING_DECISION,
        COMPLETED,
        FAILED,
        DISMISSED,
    }

    data class Snapshot(
        val sessionId: String,
        val phase: Phase,
        val title: String,
        val progressPercent: Int?,
        val canPromote: Boolean,
        val dismissed: Boolean,
    )

    private var current: Snapshot? = null

    fun current(): Snapshot? = current

    fun startOrUpdate(
        sessionId: String,
        phase: Phase,
        title: String,
        progressPercent: Int? = null,
        sdkInt: Int = 36,
    ): Snapshot {
        val clamped = progressPercent?.coerceIn(0, 100)
        val snapshot = Snapshot(
            sessionId = sessionId,
            phase = phase,
            title = title,
            progressPercent = clamped,
            canPromote = supportsPromotedNotifications(sdkInt) &&
                (phase == Phase.RUNNING || phase == Phase.WAITING_DECISION),
            dismissed = phase == Phase.DISMISSED,
        )
        current = snapshot
        return snapshot
    }

    fun dismiss(sessionId: String): Snapshot? {
        val existing = current ?: return null
        if (existing.sessionId != sessionId) return existing
        val dismissed = existing.copy(
            phase = Phase.DISMISSED,
            canPromote = false,
            dismissed = true,
        )
        current = dismissed
        return dismissed
    }

    fun shouldShowOngoing(snapshot: Snapshot?): Boolean {
        if (snapshot == null || snapshot.dismissed) return false
        return snapshot.phase == Phase.RUNNING || snapshot.phase == Phase.WAITING_DECISION
    }

    companion object {
        /** Android 16 (API 36) introduces promoted Live Updates notifications. */
        const val API_PROMOTED_NOTIFICATIONS = 36
        const val PERMISSION_POST_PROMOTED_NOTIFICATIONS = "android.permission.POST_PROMOTED_NOTIFICATIONS"

        fun supportsPromotedNotifications(sdkInt: Int): Boolean = sdkInt >= API_PROMOTED_NOTIFICATIONS
    }
}
