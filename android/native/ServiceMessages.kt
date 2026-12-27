// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.content.Context
import android.content.res.Configuration
import android.widget.Toast

private val ServiceNotice.resource: Int
    get() =
        when (this) {
            ServiceNotice.NETWORK_STOP -> R.string.network_stop
            ServiceNotice.TRANSFER_FAILED -> R.string.transfer_failed
            ServiceNotice.FOREGROUND_STOP_FAILED -> R.string.foreground_stop_failed
            ServiceNotice.SESSION_TIMEOUT -> R.string.session_timeout
            ServiceNotice.LAN_FAILED -> R.string.lan_failed
            ServiceNotice.PARTIAL_ZIP -> R.string.partial_zip
            ServiceNotice.TRANSFER_BACKGROUND -> R.string.transfer_background
            ServiceNotice.TRANSFER_INTERRUPTED -> R.string.transfer_interrupted
            ServiceNotice.RESTORED -> R.string.restored
            ServiceNotice.RESTORE_UNCERTAIN -> R.string.restore_uncertain
            ServiceNotice.SAVE_FAILED -> R.string.save_failed
        }

internal fun Context.serviceAlerts(): ServiceAlerts {
    val prefs = getSharedPreferences("alerts", Context.MODE_PRIVATE)
    return ServiceAlerts({ prefs.getString(it, null) }, { key, value ->
        prefs.edit().putString(key, value).apply()
    })
}

private val delivery = NoticeDelivery()

internal class ServiceMessages(
    private val context: Context,
) {
    private val alerts = context.serviceAlerts()

    fun start() {
        delivery.start()
        resume()
    }

    fun stop() = delivery.stop()

    fun report(
        notice: ServiceNotice,
        urgent: Boolean = false,
    ) = delivery.report(alerts, notice, urgent, ::show)

    fun remember(
        notice: ServiceNotice,
        urgent: Boolean,
    ) {
        alerts.remember(notice, urgent)
    }

    fun resume() {
        alerts.takeAll().forEach(::show)
    }

    val language get() = alerts.language

    private fun show(notice: ServiceNotice) {
        val localized = context.localized(language)
        Toast.makeText(context, localized.getString(notice.resource), Toast.LENGTH_LONG).show()
    }
}

internal fun Context.localized(locale: java.util.Locale?): Context =
    if (locale == null) this else createConfigurationContext(Configuration().apply { setLocale(locale) })
