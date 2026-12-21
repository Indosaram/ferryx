package com.ferryx.mobile

import java.io.File
import java.nio.file.Files

private fun assertEq(actual: Any?, expected: Any?, label: String) {
    if (actual != expected) {
        throw AssertionError("$label failed: expected=<$expected> actual=<$actual>")
    }
}

private fun assertTrue(condition: Boolean, label: String) {
    if (!condition) throw AssertionError("$label failed")
}

fun main() {
    // 1. Filename sanitization blocks path traversal and non-ASCII characters
    assertEq(ReceivedShareStore.sanitizeFilename("../../etc/passwd"), "passwd", "unix traversal")
    assertEq(ReceivedShareStore.sanitizeFilename("..\\..\\windows\\win.ini"), "win.ini", "windows traversal")
    assertEq(ReceivedShareStore.sanitizeFilename("hello world🔥.png"), "hello_world__.png", "non-ascii sanitization")
    assertEq(ReceivedShareStore.sanitizeFilename("..."), "shared.bin", "dots-only fallback")
    assertEq(ReceivedShareStore.sanitizeFilename(""), "shared.bin", "empty fallback")

    // 2. Max filename length <= 128 preserving extension
    val veryLong = "a".repeat(200) + ".jpg"
    val sanitizedLong = ReceivedShareStore.sanitizeFilename(veryLong)
    assertTrue(sanitizedLong.length <= 128, "length <= 128")
    assertTrue(sanitizedLong.endsWith(".jpg"), "extension preserved")

    // 3. 24-hour TTL cleanup skips in-flight active share UUIDs
    val root = Files.createTempDirectory("ferryx-share-test-").toFile()
    try {
        val now = 1_800_000_000_000L
        val twentyFiveHoursAgo = now - (25L * 60L * 60L * 1000L)
        val oneHourAgo = now - (1L * 60L * 60L * 1000L)

        val expiredFile = ReceivedShareStore.writeText(root, "uuid-expired", "old.txt", "stale")
        expiredFile.parentFile.setLastModified(twentyFiveHoursAgo)

        val activeOldFile = ReceivedShareStore.writeText(root, "uuid-active", "inflight.txt", "busy")
        activeOldFile.parentFile.setLastModified(twentyFiveHoursAgo)

        val freshFile = ReceivedShareStore.writeText(root, "uuid-fresh", "new.txt", "fresh")
        freshFile.parentFile.setLastModified(oneHourAgo)

        val removed = ReceivedShareStore.pruneExpired(
            inboxRoot = root,
            nowMillis = now,
            activeShareIds = setOf("uuid-active"),
        )
        assertEq(removed, listOf("uuid-expired"), "only expired inactive removed")
        assertTrue(!File(root, "uuid-expired").exists(), "expired dir removed")
        assertTrue(File(root, "uuid-active").exists(), "active dir retained despite age")
        assertTrue(File(root, "uuid-fresh").exists(), "fresh dir retained")
    } finally {
        root.deleteRecursively()
    }

    println("ReceivedShareTest: PASS (3 checks)")
}
