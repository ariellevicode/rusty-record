package com.rustyrecord.app

import android.annotation.SuppressLint
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.support.v4.media.MediaMetadataCompat
import android.support.v4.media.session.MediaSessionCompat
import android.support.v4.media.session.PlaybackStateCompat
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import androidx.media.AudioAttributesCompat
import androidx.media.AudioFocusRequestCompat
import androidx.media.AudioManagerCompat
import androidx.media.session.MediaButtonReceiver

/** What the Rust audio engine is doing, as shown on the notification / lock screen. */
data class NowPlaying(
    val active: Boolean,
    val playing: Boolean,
    val title: String,
    val artist: String,
    val cover: String?,
    val positionMs: Long,
    val durationMs: Long,
    /** 0 off, 1 repeat all, 2 repeat one (loop the current song). */
    val repeat: Int = 0,
)

/**
 * Keeps the app alive while music plays in the background and gives it a
 * media notification, lock-screen controls, headset buttons, audio focus
 * (pause for calls / other apps) and "headphones unplugged → pause".
 *
 * The audio itself is played by the Rust engine (rr-core), not here.
 */
class PlaybackService : Service() {
    companion object {
        private const val TAG = "RustyRecord"
        private const val CHANNEL = "playback"
        private const val NOTIFICATION_ID = 1
        /** The repeat button on the notification and in Android's media controls. */
        private const val ACTION_REPEAT = "com.rustyrecord.app.REPEAT"

        private val main = Handler(Looper.getMainLooper())

        @Volatile
        private var instance: PlaybackService? = null
        private var latest: NowPlaying? = null

        /** Called from the plugin whenever the song or play/pause changes. */
        fun update(ctx: Context, np: NowPlaying) {
            main.post {
                latest = np
                val svc = instance
                when {
                    svc != null -> svc.apply(np)
                    np.active && np.playing -> try {
                        ContextCompat.startForegroundService(ctx, Intent(ctx, PlaybackService::class.java))
                    } catch (e: Exception) {
                        // Android 12+ refuses to start it from the background; music
                        // still plays, just without the notification until reopened.
                        Log.w(TAG, "couldn't start playback service", e)
                    }
                }
            }
        }
    }

    private lateinit var session: MediaSessionCompat
    private lateinit var audio: AudioManager
    private var wakeLock: PowerManager.WakeLock? = null
    private var focusRequest: AudioFocusRequestCompat? = null
    private var resumeOnFocusGain = false
    private var noisyRegistered = false
    private var shown: NowPlaying? = null
    private var coverPath: String? = null
    private var coverBitmap: Bitmap? = null
    private var foreground = false

    private val noisy = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action == AudioManager.ACTION_AUDIO_BECOMING_NOISY) RrNative.send(RrNative.PAUSE)
        }
    }

    override fun onCreate() {
        super.onCreate()
        instance = this
        audio = getSystemService(Context.AUDIO_SERVICE) as AudioManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val ch = NotificationChannel(CHANNEL, "Playback", NotificationManager.IMPORTANCE_LOW)
            ch.setShowBadge(false)
            getSystemService(NotificationManager::class.java).createNotificationChannel(ch)
        }
        session = MediaSessionCompat(this, "RustyRecord").apply {
            setCallback(object : MediaSessionCompat.Callback() {
                override fun onPlay() = RrNative.send(RrNative.PLAY)
                override fun onPause() = RrNative.send(RrNative.PAUSE)
                override fun onStop() = RrNative.send(RrNative.PAUSE)
                override fun onSkipToNext() = RrNative.send(RrNative.NEXT)
                override fun onSkipToPrevious() = RrNative.send(RrNative.PREV)
                override fun onSeekTo(pos: Long) = RrNative.send(RrNative.SEEK, pos / 1000.0)
                // Bluetooth devices, Android Auto and watches set a repeat mode directly.
                override fun onSetRepeatMode(mode: Int) = RrNative.send(
                    RrNative.REPEAT,
                    when (mode) {
                        PlaybackStateCompat.REPEAT_MODE_ONE -> 2.0
                        PlaybackStateCompat.REPEAT_MODE_ALL, PlaybackStateCompat.REPEAT_MODE_GROUP -> 1.0
                        else -> 0.0
                    },
                )
                override fun onCustomAction(action: String?, extras: android.os.Bundle?) {
                    if (action == ACTION_REPEAT) RrNative.send(RrNative.REPEAT, -1.0)
                }
            })
            setSessionActivity(openAppIntent())
            isActive = true
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // Headset / notification buttons arrive here as MEDIA_BUTTON intents.
        if (intent?.action == ACTION_REPEAT) RrNative.send(RrNative.REPEAT, -1.0)
        else MediaButtonReceiver.handleIntent(session, intent)
        val np = latest ?: shown
        if (np != null) apply(np) else goForeground(buildNotification(NowPlaying(true, false, "Rusty Record", "", null, 0, 0)))
        return START_NOT_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onTaskRemoved(rootIntent: Intent?) {
        // Swiped away from recents while paused: nothing left to do.
        if (shown?.playing != true) stopSelf()
    }

    override fun onDestroy() {
        instance = null
        releaseWakeLock()
        abandonFocus()
        unregisterNoisy()
        session.isActive = false
        session.release()
        super.onDestroy()
    }

    fun apply(np: NowPlaying) {
        shown = np
        if (!np.active) {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
            foreground = false
            stopSelf()
            return
        }
        if (np.cover != coverPath) {
            coverPath = np.cover
            coverBitmap = np.cover?.let { loadCover(it) }
        }
        session.setMetadata(
            MediaMetadataCompat.Builder()
                .putString(MediaMetadataCompat.METADATA_KEY_TITLE, np.title)
                .putString(MediaMetadataCompat.METADATA_KEY_ARTIST, np.artist)
                .putLong(MediaMetadataCompat.METADATA_KEY_DURATION, np.durationMs)
                .putBitmap(MediaMetadataCompat.METADATA_KEY_ALBUM_ART, coverBitmap)
                .build()
        )
        session.setRepeatMode(
            when (np.repeat) {
                2 -> PlaybackStateCompat.REPEAT_MODE_ONE
                1 -> PlaybackStateCompat.REPEAT_MODE_ALL
                else -> PlaybackStateCompat.REPEAT_MODE_NONE
            }
        )
        session.setPlaybackState(
            PlaybackStateCompat.Builder()
                .setActions(
                    PlaybackStateCompat.ACTION_PLAY or PlaybackStateCompat.ACTION_PAUSE or
                        PlaybackStateCompat.ACTION_PLAY_PAUSE or PlaybackStateCompat.ACTION_SKIP_TO_NEXT or
                        PlaybackStateCompat.ACTION_SKIP_TO_PREVIOUS or PlaybackStateCompat.ACTION_SEEK_TO or
                        PlaybackStateCompat.ACTION_STOP or PlaybackStateCompat.ACTION_SET_REPEAT_MODE
                )
                // Android 13+ draws this next to the media player's other buttons.
                .addCustomAction(
                    PlaybackStateCompat.CustomAction.Builder(ACTION_REPEAT, repeatLabel(np.repeat), repeatIcon(np.repeat)).build()
                )
                .setState(
                    if (np.playing) PlaybackStateCompat.STATE_PLAYING else PlaybackStateCompat.STATE_PAUSED,
                    np.positionMs,
                    if (np.playing) 1f else 0f,
                )
                .build()
        )
        val notification = buildNotification(np)
        if (np.playing) {
            requestFocus()
            registerNoisy()
            acquireWakeLock()
            goForeground(notification)
        } else {
            releaseWakeLock()
            unregisterNoisy()
            if (!resumeOnFocusGain) abandonFocus()
            // Paused: the notification stays (and can be swiped away), but the
            // app no longer claims to be busy.
            if (foreground) {
                ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_DETACH)
                foreground = false
            }
            notifyQuietly(notification)
        }
    }

    private fun goForeground(n: Notification) {
        val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK else 0
        try {
            ServiceCompat.startForeground(this, NOTIFICATION_ID, n, type)
            foreground = true
        } catch (e: Exception) {
            Log.w(TAG, "startForeground failed", e)
            notifyQuietly(n)
        }
    }

    @SuppressLint("MissingPermission")
    private fun notifyQuietly(n: Notification) {
        try {
            getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, n)
        } catch (e: Exception) {
            Log.w(TAG, "notify failed", e)
        }
    }

    private fun buildNotification(np: NowPlaying): Notification {
        fun action(icon: Int, title: String, what: Long) = NotificationCompat.Action(
            icon, title, MediaButtonReceiver.buildMediaButtonPendingIntent(this, what)
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_rr_note)
            .setContentTitle(np.title)
            .setContentText(np.artist)
            .setLargeIcon(coverBitmap)
            .setContentIntent(openAppIntent())
            .setDeleteIntent(MediaButtonReceiver.buildMediaButtonPendingIntent(this, PlaybackStateCompat.ACTION_STOP))
            .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
            .setOnlyAlertOnce(true)
            .setShowWhen(false)
            .setOngoing(np.playing)
            .addAction(action(android.R.drawable.ic_media_previous, "Previous", PlaybackStateCompat.ACTION_SKIP_TO_PREVIOUS))
            .addAction(
                if (np.playing) action(android.R.drawable.ic_media_pause, "Pause", PlaybackStateCompat.ACTION_PAUSE)
                else action(android.R.drawable.ic_media_play, "Play", PlaybackStateCompat.ACTION_PLAY)
            )
            .addAction(action(android.R.drawable.ic_media_next, "Next", PlaybackStateCompat.ACTION_SKIP_TO_NEXT))
            .addAction(NotificationCompat.Action(repeatIcon(np.repeat), repeatLabel(np.repeat), repeatIntent()))
            .setStyle(
                androidx.media.app.NotificationCompat.MediaStyle()
                    .setMediaSession(session.sessionToken)
                    .setShowActionsInCompactView(0, 1, 2)
            )
            .build()
    }

    private fun repeatIcon(repeat: Int) = when (repeat) {
        2 -> R.drawable.ic_rr_repeat_one
        1 -> R.drawable.ic_rr_repeat
        else -> R.drawable.ic_rr_repeat_off
    }

    /** Says what the button shows now; pressing it moves to the next mode. */
    private fun repeatLabel(repeat: Int) = when (repeat) {
        2 -> "Repeating this song"
        1 -> "Repeating all"
        else -> "Repeat is off"
    }

    private fun repeatIntent(): PendingIntent {
        val i = Intent(this, PlaybackService::class.java).setAction(ACTION_REPEAT)
        return PendingIntent.getService(this, 1, i, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
    }

    private fun openAppIntent(): PendingIntent {
        val i = Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP)
        return PendingIntent.getActivity(this, 0, i, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
    }

    private fun loadCover(path: String): Bitmap? = try {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeFile(path, bounds)
        var sample = 1
        while (bounds.outWidth / (sample * 2) >= 512 && bounds.outHeight / (sample * 2) >= 512) sample *= 2
        BitmapFactory.decodeFile(path, BitmapFactory.Options().apply { inSampleSize = sample })
    } catch (e: Exception) {
        null
    }

    // ---- audio focus: pause for phone calls and other apps ----

    private fun requestFocus() {
        if (focusRequest != null) return
        val req = AudioFocusRequestCompat.Builder(AudioManagerCompat.AUDIOFOCUS_GAIN)
            .setAudioAttributes(
                AudioAttributesCompat.Builder()
                    .setUsage(AudioAttributesCompat.USAGE_MEDIA)
                    .setContentType(AudioAttributesCompat.CONTENT_TYPE_MUSIC)
                    .build()
            )
            .setOnAudioFocusChangeListener { change ->
                when (change) {
                    AudioManager.AUDIOFOCUS_LOSS -> {
                        resumeOnFocusGain = false
                        RrNative.send(RrNative.PAUSE)
                        abandonFocus()
                    }
                    AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> {
                        resumeOnFocusGain = shown?.playing == true
                        RrNative.send(RrNative.PAUSE)
                    }
                    AudioManager.AUDIOFOCUS_GAIN -> {
                        if (resumeOnFocusGain) RrNative.send(RrNative.PLAY)
                        resumeOnFocusGain = false
                    }
                }
            }
            .build()
        if (AudioManagerCompat.requestAudioFocus(audio, req) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
            focusRequest = req
        }
    }

    private fun abandonFocus() {
        focusRequest?.let { AudioManagerCompat.abandonAudioFocusRequest(audio, it) }
        focusRequest = null
    }

    private fun registerNoisy() {
        if (noisyRegistered) return
        ContextCompat.registerReceiver(
            this, noisy, IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY), ContextCompat.RECEIVER_NOT_EXPORTED
        )
        noisyRegistered = true
    }

    private fun unregisterNoisy() {
        if (!noisyRegistered) return
        try {
            unregisterReceiver(noisy)
        } catch (_: Exception) {
        }
        noisyRegistered = false
    }

    // Keeps the CPU awake with the screen off so the next song starts on time.
    @SuppressLint("WakelockTimeout")
    private fun acquireWakeLock() {
        if (wakeLock?.isHeld == true) return
        val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
        wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "RustyRecord:playback").apply {
            setReferenceCounted(false)
            acquire()
        }
    }

    private fun releaseWakeLock() {
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
    }
}
