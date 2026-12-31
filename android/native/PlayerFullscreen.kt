// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

import android.graphics.Color
import android.graphics.Insets
import android.view.View
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.webkit.WebView
import android.widget.FrameLayout
import androidx.activity.OnBackPressedCallback

internal class PlayerFullscreen(
    private val activity: MainActivity,
    stopBarVisible: () -> Boolean,
) {
    private val frame get() = activity.requireViewById<FrameLayout>(android.R.id.content)
    private var lastCutout: PlayerInsets? = PlayerInsets.NONE
    private var previousBehavior: Int? = null
    private var previousFocus: View? = null
    private val back =
        object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = session.exit()
        }
    val session = FullscreenSession<View>(::attach, ::detach, ::setImmersive, stopBarVisible)

    // The content frame consumes WindowInsets, so CSS env() cannot see the cutout.
    // Send only the part that isn't already covered by the caption bar or IME.
    fun applyCutout(
        web: WebView,
        cutout: Insets,
        padding: Insets,
    ) {
        fun Insets.edges() = PlayerInsets(left, top, right, bottom)
        val safe = if (session.active) cutout.edges().inside(padding.edges()) else PlayerInsets.NONE
        if (lastCutout == safe) return
        lastCutout = safe
        val pixels = "[${safe.left},${safe.top},${safe.right},${safe.bottom}]"
        web.evaluateJavascript(
            "document.dispatchEvent(new CustomEvent('torrplay-player-cutout', {detail: $pixels}))",
            null,
        )
    }

    private fun attach(view: View): Boolean {
        if (activity.isFinishing || activity.isDestroyed || view.parent != null) return false
        previousFocus = activity.currentFocus
        frame.addView(view, FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT)
        view.requestFocus()
        // Register after Wry so Back leaves fullscreen before navigating history.
        activity.onBackPressedDispatcher.addCallback(activity, back)
        return true
    }

    private fun detach(view: View) {
        back.remove()
        frame.removeView(view)
        previousFocus?.requestFocus()
        previousFocus = null
    }

    private fun setImmersive(enabled: Boolean) {
        // A new session or display configuration can change the CSS pixel
        // ratio even if Android reports the same physical cutout.
        if (enabled) lastCutout = null
        frame.setBackgroundColor(if (enabled) Color.BLACK else activity.getColor(R.color.torrplay_surface))
        activity.window.insetsController?.let { controller ->
            if (enabled) {
                if (previousBehavior == null) previousBehavior = controller.systemBarsBehavior
                controller.systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                controller.hide(WindowInsets.Type.systemBars())
            } else {
                previousBehavior?.let { controller.systemBarsBehavior = it }
                previousBehavior = null
                controller.show(WindowInsets.Type.systemBars())
            }
        }
        frame.requestApplyInsets()
    }
}
