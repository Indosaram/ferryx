package com.ferryx.mobile

/**
 * The decisions of the Android mail alert path, free of Android classes so they are tested on
 * the JVM. `MailSyncWork.kt`, `MailPeriodicWork.kt`, `MailNoticeBridge` and the FCM service
 * apply them.
 */
object MailPolicy {
    const val SIGNAL_WORK = "ferryx-mail-signal"
    const val PERIODIC_WORK = "ferryx-mail-periodic"
    const val PERIODIC_MINUTES = 15L
    const val MAX_ATTEMPTS = 3
    private const val LEDGER_LIMIT = 500

    /** `RemoteMessage.PRIORITY_HIGH`. */
    private const val PRIORITY_HIGH = 1

    /** The signals that may mean new mail; the others are handled at once, not as work. */
    private val MAIL_KINDS = setOf("gmail-changed", "outlook-arrived", "watched-arrived")

    fun needsWork(kind: String?): Boolean = kind in MAIL_KINDS || kind == "refresh-pulse"

    /**
     * Whether mail alerts are best effort after this message. A mail signal FCM delivered below
     * the priority it was sent with sets it; a later one delivered undowngraded clears it.
     */
    fun bestEffort(current: Boolean, kind: String?, originalPriority: Int, priority: Int): Boolean =
        if ((kind !in MAIL_KINDS && kind != "sealed-envelope") || originalPriority != PRIORITY_HIGH) current
        else priority != PRIORITY_HIGH

    /** The codes of `PushBridge.signal`: 3 timed out, 4 failed. */
    fun retry(code: Int, attempt: Int): Boolean = (code == 3 || code == 4) && attempt + 1 < MAX_ATTEMPTS

    /** The unique periodic job exists exactly while a local account does. */
    fun reconcilePeriodic(hasAccount: Boolean, schedule: () -> Unit, cancel: () -> Unit) {
        if (hasAccount) schedule() else cancel()
    }

    /** The ledger with `key` added, or `null` when it was already announced. */
    fun announce(ledger: String, key: String): String? {
        val keys = ledger.lines().filter { it.isNotEmpty() }
        if (key in keys) return null
        return (keys + key).takeLast(LEDGER_LIMIT).joinToString("\n")
    }
}
