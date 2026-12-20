package com.rustyrecord.app

import android.util.Log

/** Calls into the Rust side (src-tauri/src/mobile.rs). */
object RrNative {
    const val PLAY = 1
    const val PAUSE = 2
    const val TOGGLE = 3
    const val NEXT = 4
    const val PREV = 5
    const val SEEK = 6
    /** A link was shared to the app; the UI fetches it with `take_shared_link`. */
    const val SHARED_LINK = 7
    /** Set the repeat mode: value 0 off, 1 repeat all, 2 repeat one; -1 = next mode. */
    const val REPEAT = 8

    @JvmStatic
    private external fun action(code: Int, value: Double)

    fun send(code: Int, value: Double = 0.0) {
        try {
            action(code, value)
        } catch (e: UnsatisfiedLinkError) {
            Log.w("RustyRecord", "native library not loaded yet", e)
        }
    }
}
