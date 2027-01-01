// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

/** WebView owns the custom view. Only a host-initiated exit needs to notify WebView. */
internal class FullscreenSession<V : Any>(
    private val attach: (V) -> Boolean,
    private val detach: (V) -> Unit,
    private val setImmersive: (Boolean) -> Unit,
    private val stopBarVisible: () -> Boolean,
) {
    private class Active<V>(
        val view: V,
        val close: () -> Unit,
    )

    private var current: Active<V>? = null
    val active get() = current != null

    fun show(
        view: V,
        close: () -> Unit,
    ) {
        if (active || stopBarVisible() || !attach(view)) {
            close()
            return
        }
        current = Active(view, close)
        refresh()
    }

    fun refresh() {
        if (active && stopBarVisible()) {
            exit()
        } else {
            setImmersive(active)
        }
    }

    fun insetTypes(
        systemBars: Int,
        captionBar: Int,
        cutout: Int,
        ime: Int,
    ): Int = (if (active) captionBar else systemBars or cutout) or ime

    fun hide() {
        val session = current ?: return
        current = null
        detach(session.view)
        setImmersive(false)
    }

    fun exit() {
        val session = current ?: return
        // The callback can synchronously deliver onHideCustomView.
        hide()
        session.close()
    }
}

/** Physical pixels still inside the WebView after native frame padding. */
internal data class PlayerInsets(
    val left: Int,
    val top: Int,
    val right: Int,
    val bottom: Int,
) {
    fun inside(frame: PlayerInsets) =
        PlayerInsets(
            (left - frame.left).coerceAtLeast(0),
            (top - frame.top).coerceAtLeast(0),
            (right - frame.right).coerceAtLeast(0),
            (bottom - frame.bottom).coerceAtLeast(0),
        )

    companion object {
        val NONE = PlayerInsets(0, 0, 0, 0)
    }
}
