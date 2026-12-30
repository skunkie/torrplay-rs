// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import org.json.JSONObject

internal class TransferNotification(
    private val service: BackendService,
) {
    private var foreground = false

    fun update(
        foregroundId: String?,
        stats: JSONObject?,
        stopping: Boolean = false,
    ) {
        val pendingStop = stopping && foreground && foregroundId == null
        if (!pendingStop && foregroundId == null) {
            if (foreground) service.stopForeground(Service.STOP_FOREGROUND_REMOVE)
            foreground = false
            return
        }
        val localized = service.localized(service.serviceAlerts().language)
        val channel = "transfers"
        val manager = requireNotNull(service.getSystemService(NotificationManager::class.java))
        manager.createNotificationChannel(
            NotificationChannel(
                channel,
                localized.getString(R.string.transfer_channel),
                NotificationManager.IMPORTANCE_LOW,
            ),
        )
        val open =
            PendingIntent.getActivity(
                service,
                0,
                Intent(service, MainActivity::class.java),
                PendingIntent.FLAG_IMMUTABLE,
            )
        val builder =
            Notification
                .Builder(service, channel)
                .setOngoing(true)
                .setContentIntent(open)
                .setOnlyAlertOnce(true)
                .setSmallIcon(R.drawable.torrplay_notification)
                .setContentTitle(
                    localized.getString(
                        if (pendingStop) R.string.stopping_transfers else R.string.foreground_service,
                    ),
                )

        fun action(
            name: String,
            id: String,
            label: Int,
        ) {
            val stop = Intent(service, BackendService::class.java).setAction(name).setIdentifier(id)
            val pending = PendingIntent.getService(service, 0, stop, PendingIntent.FLAG_IMMUTABLE)
            builder.addAction(Notification.Action.Builder(null, localized.getString(label), pending).build())
        }
        if (foregroundId != null) {
            action("disableForeground", foregroundId, R.string.disable_foreground)
        }
        if (stats != null) {
            val units = localized.resources.getStringArray(R.array.transfer_units)
            val locale = localized.resources.configuration.locales[0]

            fun rate(key: String) = transferSize(stats.getLong(key), locale, units)
            builder.setContentText(
                localized.getString(
                    R.string.transfer_rates,
                    stats.getInt("streaming_torrents"),
                    rate("down"),
                    rate("up"),
                ),
            )
        }
        val notification = builder.build()
        if (foreground) {
            manager.notify(1, notification)
        } else {
            service.startForeground(1, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        }
        foreground = true
    }
}
