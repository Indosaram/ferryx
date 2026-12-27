package com.ferryx.mobile

import java.io.File
import java.io.InputStream
import java.nio.charset.StandardCharsets
import java.util.UUID

/**
 * Pure-JVM store for inbound Android share payloads (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`).
 *
 * Enforces filename sanitization (no path traversal, ASCII-safe, `<= 128` characters) and
 * 24-hour TTL cleanup that skips in-flight active share UUIDs.
 */
object ReceivedShareStore {
    const val MAX_FILENAME_LENGTH = 128
    /** Kept in step with `MAX_TOTAL_BYTES` in src-tauri/src/mail/inbound.rs. */
    const val MAX_FILE_BYTES = 25L * 1024L * 1024L
    const val TTL_MILLIS = 24L * 60L * 60L * 1000L

    /**
     * A `mailto:` link waiting for a mail draft. [sanitizeFilename] never yields a leading dot,
     * so no shared file can take this name.
     */
    const val MAILTO_MARKER = ".mailto"

    fun writeMailto(inboxRoot: File, shareId: String, url: String): File {
        val safeId = sanitizeFilename(shareId, defaultName = UUID.randomUUID().toString())
        val dir = File(inboxRoot, safeId).apply { mkdirs() }
        return File(dir, MAILTO_MARKER).also { it.writeText(url, StandardCharsets.UTF_8) }
    }

    fun sanitizeFilename(raw: String?, defaultName: String = "shared.bin"): String {
        if (raw.isNullOrBlank()) return defaultName
        val normalized = raw.replace('\\', '/')
        val leaf = normalized.substringAfterLast('/')
        val sb = StringBuilder(leaf.length)
        for (ch in leaf) {
            val safe = ch in 'a'..'z' || ch in 'A'..'Z' || ch in '0'..'9' || ch == '-' || ch == '_' || ch == '.'
            sb.append(if (safe) ch else '_')
        }
        var cleaned = sb.toString().trim('.')
        while (cleaned.contains("..")) {
            cleaned = cleaned.replace("..", ".")
        }
        cleaned = cleaned.trim('.')
        if (cleaned.isEmpty()) return defaultName
        if (cleaned.length > MAX_FILENAME_LENGTH) {
            val dot = cleaned.lastIndexOf('.')
            cleaned = if (dot > 0 && cleaned.length - dot <= 12) {
                val ext = cleaned.substring(dot)
                val stemLimit = (MAX_FILENAME_LENGTH - ext.length).coerceAtLeast(1)
                cleaned.substring(0, stemLimit) + ext
            } else {
                cleaned.substring(0, MAX_FILENAME_LENGTH)
            }
        }
        return cleaned
    }

    fun writeStream(
        inboxRoot: File,
        shareId: String = UUID.randomUUID().toString(),
        rawFilename: String?,
        input: InputStream,
    ): File {
        val safeId = sanitizeFilename(shareId, defaultName = UUID.randomUUID().toString())
        val dir = File(inboxRoot, safeId).apply { mkdirs() }
        val safeName = sanitizeFilename(rawFilename)
        var target = File(dir, safeName)
        var copy = 1
        // Two shared files may carry one name; neither may replace the other.
        while (target.exists()) {
            copy++
            target = File(dir, "$copy-$safeName")
        }
        target.outputStream().use { out ->
            // One byte past the limit is enough for the reader to refuse it; the rest of an
            // endless or huge stream never reaches the disk.
            val buffer = ByteArray(64 * 1024)
            var left = MAX_FILE_BYTES + 1
            while (left > 0) {
                val read = input.read(buffer, 0, minOf(left, buffer.size.toLong()).toInt())
                if (read < 0) break
                out.write(buffer, 0, read)
                left -= read
            }
        }
        return target
    }

    fun writeText(
        inboxRoot: File,
        shareId: String = UUID.randomUUID().toString(),
        rawFilename: String = "shared-text.txt",
        text: String,
    ): File {
        return writeStream(
            inboxRoot = inboxRoot,
            shareId = shareId,
            rawFilename = rawFilename,
            input = text.byteInputStream(StandardCharsets.UTF_8),
        )
    }

    /**
     * Deletes share directories older than [ttlMillis] while preserving any UUID listed in
     * [activeShareIds] (in-flight shares). Returns the list of removed directory names.
     */
    fun pruneExpired(
        inboxRoot: File,
        nowMillis: Long = System.currentTimeMillis(),
        activeShareIds: Set<String> = emptySet(),
        ttlMillis: Long = TTL_MILLIS,
    ): List<String> {
        if (!inboxRoot.exists() || !inboxRoot.isDirectory) return emptyList()
        val removed = mutableListOf<String>()
        val children = inboxRoot.listFiles() ?: return emptyList()
        for (child in children) {
            if (!child.isDirectory) continue
            if (activeShareIds.contains(child.name)) continue
            val ageMillis = nowMillis - child.lastModified()
            if (ageMillis > ttlMillis) {
                if (child.deleteRecursively()) {
                    removed.add(child.name)
                }
            }
        }
        return removed
    }
}
