package com.ferryx.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.Context
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.OutOfQuotaPolicy
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import androidx.work.workDataOf
import org.json.JSONObject

/**
 * The sync behind one mail signal, as unique expedited work so it survives the process. It runs
 * the native signal entry, which opens the store without workers, syncs and announces new mail.
 */
class MailSyncWork(context: Context, parameters: WorkerParameters) : Worker(context, parameters) {
    override fun doWork(): Result {
        val signal = inputData.getString(SIGNAL)
        val code = if (signal == null) {
            PushBridge.deletedMessages(applicationContext)
        } else {
            val json = JSONObject(signal)
            PushBridge.signal(applicationContext, json.keys().asSequence().associateWith { json.getString(it) })
        }
        return if (MailPolicy.retry(code, runAttemptCount)) Result.retry() else Result.success()
    }

    /** Android 11 and older run expedited work as a foreground service, which needs this. */
    override fun getForegroundInfo(): ForegroundInfo {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            applicationContext.getSystemService(NotificationManager::class.java).createNotificationChannel(
                NotificationChannel(
                    CHANNEL,
                    applicationContext.getString(R.string.mail_sync_channel),
                    NotificationManager.IMPORTANCE_MIN,
                ),
            )
        }
        val notification = NotificationCompat.Builder(applicationContext, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle(applicationContext.getString(R.string.mail_checking))
            .build()
        return ForegroundInfo(FOREGROUND_ID, notification)
    }

    companion object {
        private const val SIGNAL = "signal"
        private const val CHANNEL = "ferryx_mail_sync"
        private const val FOREGROUND_ID = 4300

        /**
         * `null` data is `onDeletedMessages`: every account is synced. A signal that arrives while
         * one runs is appended, not dropped.
         */
        fun enqueue(context: Context, data: Map<String, String>?) {
            val request = OneTimeWorkRequestBuilder<MailSyncWork>()
                .setInputData(workDataOf(SIGNAL to data?.let { JSONObject(it).toString() }))
                .setExpedited(OutOfQuotaPolicy.RUN_AS_NON_EXPEDITED_WORK_REQUEST)
                .build()
            WorkManager.getInstance(context)
                .enqueueUniqueWork(MailPolicy.SIGNAL_WORK, ExistingWorkPolicy.APPEND_OR_REPLACE, request)
        }
    }
}
