package com.ferryx.mobile

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import java.io.File

/**
 * Receives the Microsoft redirect (`msauth://com.ferryx.mobile/<signature hash>`) from the system
 * browser, leaves it in no-backup storage and brings the app forward. Rust reads it from there, so
 * it also reaches an app the system killed while the browser was in front, and checks it against
 * the pending sign-in: nothing here is trusted.
 */
class MailAuthRedirectActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val redirect = intent?.data
        if (redirect != null && redirect.scheme == "msauth") {
            File(noBackupFilesDir, REDIRECT_FILE).writeText(redirect.toString())
            startActivity(
                Intent(this, MainActivity::class.java)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            )
        }
        finish()
    }

    private companion object {
        /** `REDIRECT_FILE` in mobile/src-tauri/src/mail/oauth.rs. */
        const val REDIRECT_FILE = "mail-oauth-redirect"
    }
}
