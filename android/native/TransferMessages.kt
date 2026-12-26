// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import java.math.RoundingMode
import java.text.NumberFormat
import java.util.Locale

private const val BINARY_UNIT = 1024

internal fun transferSize(
    bytes: Long,
    locale: Locale,
    units: Array<String>,
): String {
    var amount = bytes.toDouble()
    var unit = 0
    while (amount >= BINARY_UNIT && unit < units.lastIndex) {
        amount /= BINARY_UNIT
        unit++
    }
    val format = NumberFormat.getNumberInstance(locale)
    format.maximumFractionDigits = 1
    format.roundingMode = RoundingMode.HALF_UP
    return format.format(amount) + "\u00a0" + units[unit]
}

internal fun lanConfirmation(
    disclosure: String,
    hosts: String,
    formatHosts: (String) -> String,
    discovery: String,
    service: String,
): String =
    listOfNotNull(
        disclosure,
        hosts
            .trim()
            .takeIf {
                it.isNotBlank()
            }?.let(formatHosts),
        discovery,
        service,
    ).joinToString("\n\n")
