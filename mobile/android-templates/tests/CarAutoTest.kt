package com.ferryx.mobile.auto

private fun assertEq(actual: Any?, expected: Any?, label: String) {
    if (actual != expected) {
        throw AssertionError("$label failed: expected=<$expected> actual=<$actual>")
    }
}

private fun assertTrue(condition: Boolean, label: String) {
    if (!condition) throw AssertionError("$label failed")
}

fun main() {
    testUtteranceResolverEnglishAndKorean()
    testUtteranceResolverNeverGuessesAmbiguous()
    testDecisionSorting()
    testJsonStatusTurnDecisionParsing()
    testConversationMessageCapSix()
    testNotificationClassifierAndDeepLinks()
    println("CarAutoTest: PASS (all checks)")
}

private fun testUtteranceResolverEnglishAndKorean() {
    val enBinary = listOf("Allow", "Deny")
    assertEq(CarUtteranceResolver.resolve("approve", enBinary), UtteranceResolution.Option(0), "en approve")
    assertEq(CarUtteranceResolver.resolve("Allow!", enBinary), UtteranceResolution.Option(0), "en allow punctuation")
    assertEq(CarUtteranceResolver.resolve("YES", enBinary), UtteranceResolution.Option(0), "en yes uppercase")
    assertEq(CarUtteranceResolver.resolve("deny", enBinary), UtteranceResolution.Option(1), "en deny")
    assertEq(CarUtteranceResolver.resolve("Reject.", enBinary), UtteranceResolution.Option(1), "en reject")
    assertEq(CarUtteranceResolver.resolve("no", enBinary), UtteranceResolution.Option(1), "en no")

    val koBinary = listOf("승인", "거절")
    assertEq(CarUtteranceResolver.resolve("승인", koBinary), UtteranceResolution.Option(0), "ko exact approve")
    assertEq(CarUtteranceResolver.resolve("승인해줘", koBinary), UtteranceResolution.Option(0), "ko colloquial approve")
    assertEq(CarUtteranceResolver.resolve("네", koBinary), UtteranceResolution.Option(0), "ko yes")
    assertEq(CarUtteranceResolver.resolve("허용", koBinary), UtteranceResolution.Option(0), "ko allow")
    assertEq(CarUtteranceResolver.resolve("거절", koBinary), UtteranceResolution.Option(1), "ko exact reject")
    assertEq(CarUtteranceResolver.resolve("거절해줘", koBinary), UtteranceResolution.Option(1), "ko colloquial reject")
    assertEq(CarUtteranceResolver.resolve("아니요", koBinary), UtteranceResolution.Option(1), "ko no")
    assertEq(CarUtteranceResolver.resolve("안 돼!", koBinary), UtteranceResolution.Option(1), "ko an-dwae")

    // Cross-language spoken replies on English / Korean option labels
    assertEq(CarUtteranceResolver.resolve("승인해줘", enBinary), UtteranceResolution.Option(0), "ko speech on en options")
    assertEq(CarUtteranceResolver.resolve("거절", enBinary), UtteranceResolution.Option(1), "ko reject on en options")
    assertEq(CarUtteranceResolver.resolve("approve", koBinary), UtteranceResolution.Option(0), "en speech on ko options")
    assertEq(CarUtteranceResolver.resolve("reject", koBinary), UtteranceResolution.Option(1), "en reject on ko options")

    // Control utterances
    assertEq(CarUtteranceResolver.resolve("skip", enBinary), UtteranceResolution.Control(ControlAction.SKIP), "en skip")
    assertEq(CarUtteranceResolver.resolve("넘겨", koBinary), UtteranceResolution.Control(ControlAction.SKIP), "ko skip")
    assertEq(CarUtteranceResolver.resolve("나중에", koBinary), UtteranceResolution.Control(ControlAction.SKIP), "ko later")
    assertEq(CarUtteranceResolver.resolve("repeat", enBinary), UtteranceResolution.Control(ControlAction.REPEAT), "en repeat")
    assertEq(CarUtteranceResolver.resolve("다시 말해줘", koBinary), UtteranceResolution.Control(ControlAction.REPEAT), "ko repeat")
    assertEq(CarUtteranceResolver.resolve("stop", enBinary), UtteranceResolution.Control(ControlAction.STOP), "en stop")
    assertEq(CarUtteranceResolver.resolve("그만", koBinary), UtteranceResolution.Control(ControlAction.STOP), "ko stop")
}

private fun testUtteranceResolverNeverGuessesAmbiguous() {
    // Multiple affirmative options ("Allow once" vs "Allow always"): generic yes/approve MUST NOT guess!
    val multiAllow = listOf("Allow once", "Allow always", "Deny")
    assertEq(CarUtteranceResolver.resolve("yes", multiAllow), UtteranceResolution.Converse("yes"), "ambiguous en yes -> converse")
    assertEq(CarUtteranceResolver.resolve("승인", multiAllow), UtteranceResolution.Converse("승인"), "ambiguous ko approve -> converse")
    assertEq(CarUtteranceResolver.resolve("Allow once", multiAllow), UtteranceResolution.Option(0), "exact allow once")
    assertEq(CarUtteranceResolver.resolve("allow always", multiAllow), UtteranceResolution.Option(1), "exact allow always")
    assertEq(CarUtteranceResolver.resolve("거절", multiAllow), UtteranceResolution.Option(2), "unambiguous reject on multi-allow")

    val koMultiAllow = listOf("한 번 허용", "항상 허용", "거절")
    assertEq(CarUtteranceResolver.resolve("허용", koMultiAllow), UtteranceResolution.Converse("허용"), "ambiguous ko multi-allow -> converse")
    assertEq(CarUtteranceResolver.resolve("한 번 허용", koMultiAllow), UtteranceResolution.Option(0), "exact ko allow once")
    assertEq(CarUtteranceResolver.resolve("아니요", koMultiAllow), UtteranceResolution.Option(2), "unambiguous ko reject")

    // Non-binary choice with no polarity words: saying "yes"/"네" MUST NOT pick option 0!
    val nonBinary = listOf("Use PostgreSQL", "Use SQLite")
    assertEq(CarUtteranceResolver.resolve("yes", nonBinary), UtteranceResolution.Converse("yes"), "non-binary yes -> converse")
    assertEq(CarUtteranceResolver.resolve("네", nonBinary), UtteranceResolution.Converse("네"), "non-binary ko yes -> converse")
    assertEq(CarUtteranceResolver.resolve("use sqlite", nonBinary), UtteranceResolution.Option(1), "exact non-binary label")

    // Negation modifier prevents matching "Do not allow" as affirmative
    val negated = listOf("Do not allow", "Allow")
    assertEq(CarUtteranceResolver.resolve("yes", negated), UtteranceResolution.Option(1), "negated option skipped")

    // Free-form supervisor question falls through verbatim
    val question = "이 명령어가 운영 DB 건드려?"
    assertEq(CarUtteranceResolver.resolve(question, listOf("Allow", "Deny")), UtteranceResolution.Converse(question), "free-form question")
}

private fun testDecisionSorting() {
    val unsorted = listOf(
        CarDecisionRecord("mac:s3", "Build", "question", "Proceed?", null, "p3", null, listOf("Yes", "No")),
        CarDecisionRecord("mac:s1", "Deploy", "approval", "Ship?", "deploy --prod", "p1", "rev1", listOf("Approve", "Reject")),
        CarDecisionRecord("mac:s2", "Shell", "permission", "Run rm?", "rm -rf dist", "p2", "rev2", listOf("Allow", "Deny")),
        CarDecisionRecord("mac:s4", "Alpha", "permission", "Write file?", null, "p4", null, listOf("Allow", "Deny")),
    )
    val sorted = CarUtteranceResolver.sortDecisions(unsorted)
    assertEq(sorted.map { it.promptId }, listOf("p4", "p2", "p1", "p3"), "decision sort permission->approval->question")
    val formatted = CarConversationPolicy.formatDecisionBody(sorted[1])
    assertTrue(formatted.contains("Command: rm -rf dist"), "decision body includes full command")
    assertTrue(formatted.contains("Run rm?"), "decision body includes question")
}

private fun testJsonStatusTurnDecisionParsing() {
    val statusJson = """{
      "signedIn": true,
      "baseUrl": "https://relay.ferryx.dev/host/mac-1",
      "activeHostId": "mac-1",
      "activeHostLabel": "MacBook Pro",
      "defaultThreadId": "thr-car-1",
      "liveVoiceAvailable": true,
      "liveVoiceProvider": "gemini",
      "pendingDecisionCount": 2
    }"""
    val status = CarBridgeJson.parseStatus(statusJson)
    assertEq(status.signedIn, true, "status signedIn")
    assertEq(status.activeHostId, "mac-1", "status activeHostId")
    assertEq(status.defaultThreadId, "thr-car-1", "status defaultThreadId")
    assertEq(status.liveVoiceAvailable, true, "status liveVoiceAvailable")
    assertEq(status.liveVoiceProvider, "gemini", "status liveVoiceProvider")
    assertEq(status.pendingDecisionCount, 2, "status pendingDecisionCount")
    assertEq(status.error, null, "status error null")

    val snakeStatus = CarBridgeJson.parseStatus("""{"signed_in":false,"error":"NOT_SIGNED_IN"}""")
    assertEq(snakeStatus.signedIn, false, "snake status signed_in false")
    assertEq(snakeStatus.error, "NOT_SIGNED_IN", "snake status error")

    val badStatus = CarBridgeJson.parseStatus("not-json")
    assertEq(badStatus.signedIn, false, "malformed status signedIn false")
    assertEq(badStatus.error, "INVALID_STATUS_JSON", "malformed status error")

    val turnCompleted = CarBridgeJson.parseTurnOutcome(
        """{"status":"completed","threadId":"thr-1","assistantTurn":{"turnId":"t-9","content":"배포가 완료되었습니다."}}""",
    )
    assertEq(turnCompleted.status, "completed", "turn completed status")
    assertEq(turnCompleted.replyText, "배포가 완료되었습니다.", "turn completed Korean reply")
    assertEq(turnCompleted.turnId, "t-9", "turn completed turnId")
    assertTrue(turnCompleted.isOk, "turn completed isOk")

    val turnStandby = CarBridgeJson.parseTurnOutcome(
        """{"error":{"code":"SUPERVISOR_STANDBY","message":"standby","details":{"holderLabel":"Studio Mac"}}}""",
    )
    assertEq(turnStandby.status, "standby", "turn standby status")
    assertEq(turnStandby.holderLabel, "Studio Mac", "turn standby holderLabel")

    val decisionsJson = """{
      "decisions": [
        {
          "sessionRef": "mac:s2",
          "title": "API Server",
          "kind": "question",
          "question": "Restart nginx?",
          "promptId": "p-q",
          "options": ["Yes", "No"]
        },
        {
          "sessionRef": "mac:s1",
          "title": "DB Migration",
          "prompt": {
            "promptId": "p-perm",
            "kind": "permission",
            "question": "Run migration?",
            "command": "prisma migrate deploy",
            "screenRevision": "rev-7",
            "options": ["Allow once", "Deny"]
          }
        }
      ]
    }"""
    val decisions = CarBridgeJson.parseDecisions(decisionsJson)
    assertEq(decisions.size, 2, "parsed 2 decisions")
    assertEq(decisions[0].promptId, "p-perm", "permission sorted first")
    assertEq(decisions[0].command, "prisma migrate deploy", "nested prompt command parsed")
    assertEq(decisions[0].screenRevision, "rev-7", "nested screenRevision parsed")
    assertEq(decisions[0].options, listOf("Allow once", "Deny"), "nested options parsed")
    assertEq(decisions[1].promptId, "p-q", "question sorted second")

    // Encode round-trip with Korean, quotes, and newlines
    val encodedTurn = CarBridgeJson.encodeSendTurnRequest(
        prompt = "상태 알려줘 \"prod\"\n빠르게",
        threadId = "thr-car",
        requestId = "req-1",
        mentions = listOf("mac:s1"),
        locale = "ko-KR",
    )
    val decodedTurnReq = CarBridgeJson.parseValueOrNull(encodedTurn) as Map<*, *>
    assertEq(decodedTurnReq["prompt"], "상태 알려줘 \"prod\"\n빠르게", "encoded prompt round-trip")
    assertEq(decodedTurnReq["threadId"], "thr-car", "encoded threadId")
    assertEq(decodedTurnReq["mentions"], listOf("mac:s1"), "encoded mentions")

    val liveStart = CarBridgeJson.parseLiveStartOutcome(
        """{"sessionId":"lv-42","provider":"openai","sampleRateInHz":16000,"sampleRateOutHz":24000,"pendingDecisionCount":1}""",
    )
    assertTrue(liveStart.ok, "liveStart ok")
    assertEq(liveStart.sessionId, "lv-42", "liveStart sessionId")
    assertEq(liveStart.provider, "openai", "liveStart provider")
    assertEq(liveStart.sampleRateInHz, 16_000, "liveStart in rate")
    assertEq(liveStart.sampleRateOutHz, 24_000, "liveStart out rate")
}

private fun testConversationMessageCapSix() {
    val tenMessages = (1..10).map { idx ->
        CarMessageRecord(
            id = "m-$idx",
            role = if (idx % 2 == 1) "user" else "assistant",
            senderName = if (idx % 2 == 1) "You" else "Ferryx Supervisor",
            text = "Turn #$idx",
            timestampMs = 1_700_000_000_000L + idx * 1_000L,
        )
    }
    val capped = CarConversationPolicy.capConversationMessages(tenMessages)
    assertEq(capped.size, 6, "capped to exactly 6 messages")
    assertEq(capped.map { it.id }, listOf("m-5", "m-6", "m-7", "m-8", "m-9", "m-10"), "keeps latest 6 chronologically")

    // Reverse-chronological input (newest first) still yields latest 6 in chronological order
    val reversedCapped = CarConversationPolicy.capConversationMessages(tenMessages.reversed())
    assertEq(reversedCapped.size, 6, "reversed capped to 6")
    assertEq(reversedCapped.map { it.id }, listOf("m-5", "m-6", "m-7", "m-8", "m-9", "m-10"), "reversed normalized chronologically")

    // JSON parseRecentMessages enforces the 6-item cap by default
    val jsonMessages = (1..8).joinToString(prefix = """{"messages":[""", postfix = "]}") { i ->
        """{"id":"j-$i","role":"assistant","text":"Reply $i","timestampMs":${1_700_000_000_000L + i * 100L}}"""
    }
    val parsedMessages = CarBridgeJson.parseRecentMessages(jsonMessages)
    assertEq(parsedMessages.size, 6, "parseRecentMessages capped to 6")
    assertEq(parsedMessages.first().id, "j-3", "parseRecentMessages keeps 6 newest")
    assertEq(parsedMessages.last().id, "j-8", "parseRecentMessages ends on newest")
}

private fun testNotificationClassifierAndDeepLinks() {
    assertTrue(
        CarConversationPolicy.isSupervisorOrDecisionAlert("/?panel=decision&session=mac%3As1"),
        "decision deepLink classified as Auto messaging alert",
    )
    assertTrue(
        CarConversationPolicy.isSupervisorOrDecisionAlert("/?panel=chat&thread=thr-123"),
        "chat deepLink classified as Auto messaging alert",
    )
    assertTrue(
        CarConversationPolicy.isSupervisorOrDecisionAlert("/#/supervisor?session=mac%3As1"),
        "legacy supervisor deepLink classified as Auto messaging alert",
    )
    assertTrue(
        CarConversationPolicy.isSupervisorOrDecisionAlert("", kind = "decision"),
        "decision kind classified as Auto messaging alert",
    )
    assertTrue(
        !CarConversationPolicy.isSupervisorOrDecisionAlert("/?panel=session&session=mac%3As1", kind = "finished", state = "done"),
        "non-supervisor generic session alert not upgraded to MessagingStyle",
    )
    assertEq(
        CarConversationPolicy.extractDecisionSessionRef("/?panel=decision&session=mac%3Asess-1"),
        "mac:sess-1",
        "extractDecisionSessionRef decodes percent encoding",
    )
    assertEq(
        CarConversationPolicy.extractChatThreadId("/?panel=chat&thread=thr-abc"),
        "thr-abc",
        "extractChatThreadId extracts thread",
    )
}
