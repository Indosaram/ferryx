package com.ferryx.mobile

import android.accounts.Account
import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.CancellationSignal
import android.os.Looper
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResult
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.credentials.CredentialManager
import androidx.credentials.CredentialManagerCallback
import androidx.credentials.CustomCredential
import androidx.credentials.GetCredentialRequest
import androidx.credentials.GetCredentialResponse
import androidx.credentials.exceptions.GetCredentialCancellationException
import androidx.credentials.exceptions.GetCredentialException
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import com.google.android.gms.auth.api.identity.AuthorizationRequest
import com.google.android.gms.auth.api.identity.AuthorizationResult
import com.google.android.gms.auth.api.identity.ClearTokenRequest
import com.google.android.gms.auth.api.identity.Identity
import com.google.android.gms.common.api.ApiException
import com.google.android.gms.common.api.CommonStatusCodes
import com.google.android.gms.common.api.Scope
import com.google.android.gms.tasks.Tasks
import com.google.android.libraries.identity.googleid.GetSignInWithGoogleOption
import com.google.android.libraries.identity.googleid.GoogleIdTokenCredential
import java.lang.ref.WeakReference
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * Mail sign-in, called over JNI from `mobile/src-tauri/src/mail/oauth_android.rs`. A refusal
 * throws an exception whose message is one of the codes the Rust side maps (`OAUTH_DENIED`,
 * `CONSENT_REQUIRED`, `OAUTH_UNAVAILABLE`, `OAUTH_FAILED`). Tokens are returned, never stored.
 */
object MailAuthBridge {
    private const val MAIL_SCOPE = "https://mail.google.com/"
    private const val CALL_SECONDS = 30L

    private class Pending {
        val done = CountDownLatch(1)
        @Volatile var result: ActivityResult? = null
    }

    @Volatile private var host: WeakReference<ComponentActivity>? = null
    @Volatile private var launcher: ActivityResultLauncher<IntentSenderRequest>? = null
    private var pending: Pending? = null

    /** Called from MainActivity.onCreate, before the activity starts, as the result API requires. */
    @JvmStatic
    fun attach(activity: ComponentActivity) {
        host = WeakReference(activity)
        launcher = activity.registerForActivityResult(ActivityResultContracts.StartIntentSenderForResult()) {
            settle(it)
        }
        activity.lifecycle.addObserver(LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_DESTROY && !activity.isChangingConfigurations) settle(null)
        })
    }

    private fun settle(result: ActivityResult?) {
        val request = synchronized(this) { pending.also { pending = null } } ?: return
        request.result = result
        request.done.countDown()
    }

    /**
     * A current Google access token for `scopes`. `rejected` is dropped from the cache first.
     * Without `interactive` no screen is ever shown: a missing grant is `CONSENT_REQUIRED`.
     */
    @JvmStatic
    fun googleToken(context: Context, email: String, rejected: String, scopes: String, interactive: String): String {
        requireWorker()
        return mapped {
            val client = Identity.getAuthorizationClient(context)
            if (rejected.isNotEmpty()) {
                Tasks.await(
                    client.clearToken(ClearTokenRequest.builder().setToken(rejected).build()),
                    CALL_SECONDS,
                    TimeUnit.SECONDS,
                )
            }
            val request = AuthorizationRequest.builder()
                .setRequestedScopes(scopes.split(' ').filter { it.isNotEmpty() }.map { Scope(it) })
            if (email.isNotEmpty()) request.setAccount(Account(email, "com.google"))
            var result = Tasks.await(client.authorize(request.build()), CALL_SECONDS, TimeUnit.SECONDS)
            if (result.hasResolution()) {
                if (interactive.isEmpty()) throw IllegalStateException("CONSENT_REQUIRED")
                result = consent(context, result)
            }
            // Granular consent lets the user leave mail access unticked.
            if (result.grantedScopes.none { it == MAIL_SCOPE }) throw IllegalStateException("OAUTH_DENIED")
            result.accessToken ?: throw IllegalStateException("OAUTH_FAILED")
        }
    }

    private fun consent(context: Context, result: AuthorizationResult): AuthorizationResult {
        val activity = host?.get() ?: throw IllegalStateException("OAUTH_UNAVAILABLE")
        val intent = result.pendingIntent ?: throw IllegalStateException("OAUTH_FAILED")
        val request = Pending()
        synchronized(this) {
            // A newer attempt replaces one the user walked away from.
            pending?.done?.countDown()
            pending = request
        }
        ContextCompat.getMainExecutor(activity).execute {
            val current = launcher
            if (current == null) settle(null)
            else current.launch(IntentSenderRequest.Builder(intent.intentSender).build())
        }
        request.done.await()
        val answer = request.result
        if (answer == null || answer.resultCode != Activity.RESULT_OK) throw IllegalStateException("OAUTH_DENIED")
        return Identity.getAuthorizationClient(context).getAuthorizationResultFromIntent(answer.data)
    }

    /** A Google ID token for the web client `serverClientId`, from Credential Manager. */
    @JvmStatic
    fun googleIdToken(context: Context, serverClientId: String, nonce: String): String {
        requireWorker()
        return mapped {
            val activity = host?.get() ?: throw IllegalStateException("OAUTH_UNAVAILABLE")
            val option = GetSignInWithGoogleOption.Builder(serverClientId)
            if (nonce.isNotEmpty()) option.setNonce(nonce)
            val done = CountDownLatch(1)
            var response: GetCredentialResponse? = null
            var failure: GetCredentialException? = null
            CredentialManager.create(context).getCredentialAsync(
                activity,
                GetCredentialRequest.Builder().addCredentialOption(option.build()).build(),
                CancellationSignal(),
                ContextCompat.getMainExecutor(activity),
                object : CredentialManagerCallback<GetCredentialResponse, GetCredentialException> {
                    override fun onResult(result: GetCredentialResponse) {
                        response = result
                        done.countDown()
                    }

                    override fun onError(e: GetCredentialException) {
                        failure = e
                        done.countDown()
                    }
                },
            )
            done.await()
            failure?.let {
                val code = if (it is GetCredentialCancellationException) "OAUTH_DENIED" else "OAUTH_FAILED"
                throw IllegalStateException(code)
            }
            val credential = response?.credential
            if (credential !is CustomCredential ||
                credential.type != GoogleIdTokenCredential.TYPE_GOOGLE_ID_TOKEN_CREDENTIAL
            ) {
                throw IllegalStateException("OAUTH_FAILED")
            }
            GoogleIdTokenCredential.createFrom(credential.data).idToken
        }
    }

    /** Opens the provider page in the system browser; the redirect arrives at MailAuthRedirectActivity. */
    @JvmStatic
    fun openBrowser(context: Context, url: String): String {
        try {
            context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        } catch (_: ActivityNotFoundException) {
            throw IllegalStateException("OAUTH_UNAVAILABLE")
        }
        return ""
    }

    private fun requireWorker() {
        check(Looper.myLooper() != Looper.getMainLooper()) { "OAUTH_UNAVAILABLE" }
    }

    /** Lets only the bridge's own codes reach Rust. */
    private fun <T> mapped(work: () -> T): T =
        try {
            work()
        } catch (e: IllegalStateException) {
            throw e
        } catch (e: Exception) {
            val cause = e.cause ?: e
            val cancelled = cause is ApiException && cause.statusCode == CommonStatusCodes.CANCELED
            throw IllegalStateException(if (cancelled) "OAUTH_DENIED" else "OAUTH_FAILED")
        }
}
