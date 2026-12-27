package com.ferryx.mobile

import android.content.Context
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.NetworkType
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import java.util.concurrent.TimeUnit

/**
 * The 15-minute mail sync, installed with or without Firebase. `mail/delivery.rs` schedules it
 * while a local account exists.
 */
class MailPeriodicWork(context: Context, parameters: WorkerParameters) : Worker(context, parameters) {
    override fun doWork(): Result {
        PushBridge.periodic(applicationContext)
        return Result.success()
    }

    companion object {
        private const val PREFS = "ferryx_mail_delivery"
        private const val BEST_EFFORT = "best_effort"

        @JvmStatic
        fun reconcile(context: Context, hasAccount: Boolean) {
            val manager = WorkManager.getInstance(context)
            MailPolicy.reconcilePeriodic(
                hasAccount,
                schedule = {
                    val request = PeriodicWorkRequestBuilder<MailPeriodicWork>(MailPolicy.PERIODIC_MINUTES, TimeUnit.MINUTES)
                        .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                        .build()
                    manager.enqueueUniquePeriodicWork(MailPolicy.PERIODIC_WORK, ExistingPeriodicWorkPolicy.KEEP, request)
                },
                cancel = { manager.cancelUniqueWork(MailPolicy.PERIODIC_WORK) },
            )
        }

        /** Records `getOriginalPriority()` against `getPriority()` of one message. */
        fun recordPriority(context: Context, kind: String?, originalPriority: Int, priority: Int) {
            val prefs = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            val current = prefs.getBoolean(BEST_EFFORT, false)
            val next = MailPolicy.bestEffort(current, kind, originalPriority, priority)
            if (next != current) prefs.edit().putBoolean(BEST_EFFORT, next).commit()
        }

        @JvmStatic
        fun downgraded(context: Context): Boolean =
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(BEST_EFFORT, false)
    }
}
