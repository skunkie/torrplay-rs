// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

package org.torrplay.android

internal fun fullscreenLifecycle() {
    fallbackStopTakesPriority()
    fullscreenInsets()
    val views = mutableListOf<String>()
    val immersive = mutableListOf<Boolean>()
    val closed = mutableListOf<String>()
    val session =
        FullscreenSession<String>(
            attach = { it != "attached elsewhere" && views.add(it) },
            detach = { check(views.remove(it)) },
            setImmersive = { immersive.add(it) },
            stopBarVisible = { false },
        )
    session.refresh()
    session.show("attached elsewhere") { closed.add("invalid") }
    check(!session.active && immersive == listOf(false) && closed == listOf("invalid"))

    session.show("video") {
        check(!session.active && views.isEmpty() && !immersive.last())
        closed.add("video")
        session.hide()
    }
    session.show("duplicate") { closed.add("duplicate") }
    // Rotation and restart must reapply immersive mode without attaching twice.
    session.refresh()
    session.refresh()
    check(session.active && views == listOf("video"))
    check(immersive == listOf(false, true, true, true))
    check(closed == listOf("invalid", "duplicate"))

    // Back, a synchronous WebView hide, and subsequent teardown close only once.
    session.exit()
    session.exit()
    check(immersive == listOf(false, true, true, true, false))
    check(closed == listOf("invalid", "duplicate", "video"))

    session.show("next") { error("WebView already exited fullscreen") }
    session.hide()
    session.hide()
    session.refresh()
    check(!session.active && views.isEmpty())
    check(immersive.takeLast(3) == listOf(true, false, false))
}

private fun fallbackStopTakesPriority() {
    var stopVisible = true
    var attached = false
    var immersive = false
    val closed = mutableListOf<String>()
    val session =
        FullscreenSession<String>(
            attach = {
                attached = true
                true
            },
            detach = { attached = false },
            setImmersive = { immersive = it },
            stopBarVisible = { stopVisible },
        )
    session.show("blocked") { closed.add("blocked") }
    check(!attached && !immersive && closed == listOf("blocked"))

    stopVisible = false
    session.show("playing") {
        check(!attached && !immersive)
        closed.add("playing")
        session.show("retry") { closed.add("retry") }
    }
    check(attached && immersive)
    stopVisible = true
    session.refresh()
    session.refresh()
    check(!session.active && !attached && !immersive)
    check(closed == listOf("blocked", "playing", "retry"))

    stopVisible = false
    session.show("next") { error("Unexpected rejection after the Stop bar disappeared") }
    check(attached && immersive)
    session.hide()
}

private fun fullscreenInsets() {
    val session = FullscreenSession<String>({ true }, {}, {}, { false })
    val status = 1
    val navigation = 2
    val caption = 4
    val cutout = 8
    val keyboard = 16
    val bars = status or navigation or caption

    fun types() = session.insetTypes(systemBars = bars, captionBar = caption, cutout = cutout, ime = keyboard)

    check(types() == bars or cutout or keyboard)
    session.show("video") {}
    // Rotation can move a cutout between edges. Only native padding can
    // reduce the space reserved for the controls, never the video itself.
    val left = PlayerInsets(60, 0, 0, 0)
    val right = PlayerInsets(0, 0, 60, 0)
    check(left.inside(PlayerInsets.NONE) == left)
    check(right.inside(PlayerInsets.NONE) == right)
    check(PlayerInsets(0, 50, 0, 30).inside(PlayerInsets(0, 20, 0, 200)) == PlayerInsets(0, 30, 0, 0))
    check(PlayerInsets.NONE.inside(left) == PlayerInsets.NONE)
    check(types() == caption or keyboard)
    session.refresh()
    check(types() == caption or keyboard)
    session.exit()
    check(types() == bars or cutout or keyboard)
}
