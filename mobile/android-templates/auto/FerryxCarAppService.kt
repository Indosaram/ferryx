package com.ferryx.mobile.auto

import android.content.Intent
import android.content.pm.ApplicationInfo
import androidx.car.app.CarAppService
import androidx.car.app.Screen
import androidx.car.app.Session
import androidx.car.app.validation.HostValidator

/**
 * Android Auto entry point for Ferryx supervisor messaging and decision approvals.
 *
 * Uses [HostValidator.ALLOW_ALL_HOSTS_VALIDATOR] for debuggable builds (DHU / emulator testing)
 * and AndroidX Car App's Play-compliant host allowlist for release builds.
 */
class FerryxCarAppService : CarAppService() {
    override fun createHostValidator(): HostValidator {
        return if ((applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0) {
            HostValidator.ALLOW_ALL_HOSTS_VALIDATOR
        } else {
            HostValidator.Builder(applicationContext)
                .addAllowedHosts(androidx.car.app.R.array.hosts_allowlist_sample)
                .build()
        }
    }

    override fun onCreateSession(): Session = SupervisorCarSession()
}

class SupervisorCarSession : Session() {
    override fun onCreateScreen(intent: Intent): Screen = SupervisorConversationScreen(carContext)
}
