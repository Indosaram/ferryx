package com.ferryx.mobile

private fun <T> expect(actual: T, expected: T, name: String) {
    if (actual != expected) throw AssertionError("$name: expected=<$expected> actual=<$actual>")
}

fun main() {
    // Unique work: only mail signals are queued, under one name per job.
    for (kind in listOf("gmail-changed", "outlook-arrived", "watched-arrived", "refresh-pulse")) {
        expect(MailPolicy.needsWork(kind), true, kind)
    }
    for (kind in listOf("registration-nonce", "attention-notice", "subscription-action", "future-kind", null)) {
        expect(MailPolicy.needsWork(kind), false, "no work for $kind")
    }
    expect(MailPolicy.SIGNAL_WORK != MailPolicy.PERIODIC_WORK, true, "distinct work names")

    // Duplicate signals, also across a process death: the ledger is only its persisted text.
    val first = MailPolicy.announce("", "a") ?: throw AssertionError("a first key is announced")
    expect(MailPolicy.announce(first, "a"), null, "duplicate")
    expect(MailPolicy.announce(String(first.toCharArray()), "b"), "a\nb", "reloaded ledger")

    expect(MailPolicy.retry(4, 0), true, "a failed pass is retried")
    expect(MailPolicy.retry(4, MailPolicy.MAX_ATTEMPTS - 1), false, "retries end")
    expect(MailPolicy.retry(0, 0), false, "a finished pass is not repeated")

    // Priority downgrade and recovery.
    expect(MailPolicy.bestEffort(false, "gmail-changed", 1, 2), true, "downgrade")
    expect(MailPolicy.bestEffort(true, "refresh-pulse", 2, 2), true, "a pulse proves nothing")
    expect(MailPolicy.bestEffort(true, "outlook-arrived", 1, 1), false, "undowngraded again")
    expect(MailPolicy.bestEffort(false, "outlook-arrived", 2, 2), false, "sent normal")
    // The periodic job: scheduled with an account, cancelled after the last one is removed.
    val periodic = mutableListOf<String>()
    for (hasAccount in listOf(true, true, false)) {
        MailPolicy.reconcilePeriodic(hasAccount, { periodic.add("schedule") }, { periodic.add("cancel") })
    }
    expect(periodic.toList(), listOf("schedule", "schedule", "cancel"), "periodic job")
    println("MailPolicyTest passed")
}
