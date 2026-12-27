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

    // A watching computer's sealed alert takes the mail path; an agent alert does not.
    expect(MailPolicy.isMailAlert("mail-new:0b5a"), true, "sealed mail alert")
    expect(MailPolicy.isMailAlert(""), false, "agent alert")
    expect(MailPolicy.MAIL_LINK, "/?panel=mail", "the tap opens Mail")

    // The account's setting applies to a computer's alert too.
    fun shown(mode: String, preview: String, category: String) =
        MailPolicy.shown(mode, preview, "새 메일", category, "Kim", " Lunch ")
    expect(shown("people", "sender_subject", "newsletter"), null, "people only drops a newsletter")
    expect(shown("people", "sender_subject", "personal"), "Kim" to "Lunch", "people only keeps a person")
    expect(shown("people", "sender_subject", ""), "Kim" to "Lunch", "unclassified alerts")
    expect(shown("all", "sender_only", "newsletter"), "Kim" to "새 메일", "sender only")
    expect(shown("all", "generic", "personal"), "Ferryx" to "새 메일", "generic")
    expect(shown("off", "sender_subject", "personal"), null, "off")

    // Priority downgrade and recovery.
    expect(MailPolicy.bestEffort(false, "gmail-changed", 1, 2), true, "downgrade")
    expect(MailPolicy.bestEffort(true, "refresh-pulse", 2, 2), true, "a pulse proves nothing")
    expect(MailPolicy.bestEffort(true, "outlook-arrived", 1, 1), false, "undowngraded again")
    expect(MailPolicy.bestEffort(false, "outlook-arrived", 2, 2), false, "sent normal")
    // A watched mailbox: it runs as work, and a downgraded delivery replaces the fast label.
    expect(MailPolicy.needsWork("watched-arrived"), true, "watched work")
    expect(MailPolicy.bestEffort(false, "watched-arrived", 1, 2), true, "watched downgrade")
    expect(MailPolicy.bestEffort(true, "watched-arrived", 1, 1), false, "watched recovery")
    // The generic alert of a failed sync goes only when nothing it may stand for is unannounced.
    expect(MailPolicy.allAnnounced("mail-new:a\nmail-new:b", "mail-new:b"), true, "all announced")
    expect(MailPolicy.allAnnounced("mail-new:a", "mail-new:a\nmail-new:c"), false, "one unannounced")
    expect(MailPolicy.allAnnounced("", ""), true, "nothing unread arrived")
    // The periodic job: scheduled with an account, cancelled after the last one is removed.
    val periodic = mutableListOf<String>()
    for (hasAccount in listOf(true, true, false)) {
        MailPolicy.reconcilePeriodic(hasAccount, { periodic.add("schedule") }, { periodic.add("cancel") })
    }
    expect(periodic.toList(), listOf("schedule", "schedule", "cancel"), "periodic job")
    println("MailPolicyTest passed")
}
