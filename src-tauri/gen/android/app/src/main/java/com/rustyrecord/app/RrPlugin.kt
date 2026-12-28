package com.rustyrecord.app

import android.app.Activity
import android.content.Intent
import android.webkit.WebView
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.util.concurrent.Executors

@InvokeArg
class ListArgs {
    lateinit var url: String
    var playlist: Boolean = false
    /** Stop after this many songs (set for Mixes, which never end). */
    var limit: Int? = null
    /** The download this lookup is for, so Cancel can stop it. */
    var job: Long? = null
}

@InvokeArg
class CancelArgs {
    var job: Long = 0
}

@InvokeArg
class StreamArgs {
    lateinit var url: String
}

@InvokeArg
class PlaybackArgs {
    var active: Boolean = false
    var playing: Boolean = false
    var title: String = ""
    var artist: String = ""
    var cover: String? = null
    var position: Double = 0.0
    var duration: Double = 0.0
    /** 0 off, 1 repeat all, 2 repeat one (loop the current song). */
    var repeat: Int = 0
}

/**
 * The Android-only parts of Rusty Record, called from Rust
 * (src-tauri/src/mobile.rs): finding YouTube streams, the media
 * notification, and links shared to the app from other apps.
 */
@TauriPlugin
class RrPlugin(private val activity: Activity) : Plugin(activity) {
    private val net = Executors.newFixedThreadPool(2)

    @Volatile
    private var sharedLink: String? = null

    override fun load(webView: WebView) {
        handleShare(activity.intent)
    }

    override fun onNewIntent(intent: Intent) {
        handleShare(intent)
    }

    private fun handleShare(intent: Intent?) {
        if (intent?.action != Intent.ACTION_SEND) return
        val text = intent.getStringExtra(Intent.EXTRA_TEXT) ?: return
        val url = Regex("https?://\\S+").find(text)?.value ?: return
        sharedLink = url
        // Consume it so a screen rotation doesn't re-share it.
        intent.action = null
        RrNative.send(RrNative.SHARED_LINK)
    }

    @Command
    fun takeSharedLink(invoke: Invoke) {
        val out = JSObject()
        sharedLink?.let { out.put("url", it) }
        sharedLink = null
        invoke.resolve(out)
    }

    @Command
    fun list(invoke: Invoke) {
        val args = invoke.parseArgs(ListArgs::class.java)
        net.execute {
            try {
                invoke.resolve(YouTube.list(args.url, args.playlist, args.limit, args.job))
            } catch (e: Throwable) {
                invoke.reject(describe(e))
            }
        }
    }

    /** The app's Cancel, while a link is still being looked up. */
    @Command
    fun cancelList(invoke: Invoke) {
        YouTube.cancel(invoke.parseArgs(CancelArgs::class.java).job)
        invoke.resolve()
    }

    @Command
    fun stream(invoke: Invoke) {
        val args = invoke.parseArgs(StreamArgs::class.java)
        net.execute {
            try {
                invoke.resolve(YouTube.stream(args.url))
            } catch (e: Throwable) {
                invoke.reject(describe(e))
            }
        }
    }

    @Command
    fun playback(invoke: Invoke) {
        val a = invoke.parseArgs(PlaybackArgs::class.java)
        PlaybackService.update(
            activity.applicationContext,
            NowPlaying(
                a.active, a.playing, a.title, a.artist, a.cover,
                (a.position * 1000).toLong(), (a.duration * 1000).toLong(), a.repeat,
            ),
        )
        invoke.resolve()
    }

    private fun describe(e: Throwable): String {
        val msg = e.message?.takeIf { it.isNotBlank() } ?: e.javaClass.simpleName
        // Keep the name of YouTube's "not a bot" refusal, so the download can
        // tell it apart and stop the rest of a Mix (rr-core direct.rs).
        if (e.javaClass.simpleName.contains("Bot")) return "${e.javaClass.simpleName}: $msg"
        return if (e is org.schabi.newpipe.extractor.exceptions.ContentNotAvailableException) {
            "This video is unavailable ($msg)"
        } else {
            msg
        }
    }
}
