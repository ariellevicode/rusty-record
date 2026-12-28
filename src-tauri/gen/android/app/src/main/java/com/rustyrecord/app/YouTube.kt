package com.rustyrecord.app

import app.tauri.plugin.JSArray
import app.tauri.plugin.JSObject
import okhttp3.Call
import okhttp3.OkHttpClient
import okhttp3.RequestBody.Companion.toRequestBody
import org.schabi.newpipe.extractor.MediaFormat
import org.schabi.newpipe.extractor.NewPipe
import org.schabi.newpipe.extractor.Page
import org.schabi.newpipe.extractor.ServiceList
import org.schabi.newpipe.extractor.downloader.Downloader
import org.schabi.newpipe.extractor.downloader.Request
import org.schabi.newpipe.extractor.downloader.Response
import org.schabi.newpipe.extractor.exceptions.ReCaptchaException
import org.schabi.newpipe.extractor.playlist.PlaylistInfo
import org.schabi.newpipe.extractor.services.youtube.YoutubeParsingHelper
import org.schabi.newpipe.extractor.stream.AudioStream
import org.schabi.newpipe.extractor.stream.AudioTrackType
import org.schabi.newpipe.extractor.stream.DeliveryMethod
import org.schabi.newpipe.extractor.stream.StreamInfo
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit

/**
 * Finds YouTube audio streams with NewPipe Extractor (the library behind the
 * NewPipe app). Only *finds* them: the download itself happens in Rust
 * (rr-core `direct.rs`), so it works the same as everything else in the app.
 */
object YouTube {
    private const val BROWSER_UA =
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0"

    /** Longest one call to YouTube may take, retries and slow replies included. */
    private const val CALL_LIMIT_S = 30L

    private val client: OkHttpClient by lazy {
        OkHttpClient.Builder()
            .readTimeout(30, TimeUnit.SECONDS)
            .connectTimeout(20, TimeUnit.SECONDS)
            // The two above are per step; this caps the whole call, so a
            // reply that trickles in can't hold a lookup forever.
            .callTimeout(CALL_LIMIT_S, TimeUnit.SECONDS)
            .build()
    }

    // Cancelling a lookup from the app: the download job a thread is listing
    // for, and that job's calls still running, so Cancel can stop them.
    internal val currentJob = ThreadLocal<Long?>()
    private val cancelledJobs: MutableSet<Long> = ConcurrentHashMap.newKeySet()
    private val runningCalls = ConcurrentHashMap<Long, MutableSet<Call>>()

    /** Stop the lookup of [job], if one is running (or about to start). */
    fun cancel(job: Long) {
        cancelledJobs.add(job)
        runningCalls[job]?.forEach { it.cancel() }
    }

    internal fun track(job: Long, call: Call) {
        runningCalls.computeIfAbsent(job) { ConcurrentHashMap.newKeySet() }.add(call)
        if (job in cancelledJobs) call.cancel()
    }

    internal fun untrack(job: Long, call: Call) {
        runningCalls[job]?.remove(call)
    }

    @Volatile
    private var ready = false

    private fun init() {
        if (ready) return
        synchronized(this) {
            if (!ready) {
                NewPipe.init(OkHttpDownloader(client))
                ready = true
            }
        }
    }

    /** How long to keep paging through a Mix before going with what we have. */
    private const val MIX_LOOKUP_MS = 60_000L

    /** Songs taken from a Mix that Rust didn't recognise (as MIX_BATCH there). */
    private const val MIX_BATCH = 50

    /**
     * One video, or every video in a playlist. With [limit] (Mixes, which
     * never end and repeat songs) it stops at that many different songs, or
     * after a minute with whatever it found. [job] is the download it's for,
     * so the app's Cancel can stop it ([cancel]).
     */
    fun list(url: String, playlist: Boolean, limit: Int? = null, job: Long? = null): JSObject {
        init()
        val entries = JSArray()
        val out = JSObject()
        if (!playlist) {
            entries.put(JSObject().put("url", url).put("title", ""))
            out.put("entries", entries)
            return out
        }
        // The minute counts from the start, the first page included.
        val started = System.currentTimeMillis()
        currentJob.set(job)
        try {
            val cancelled = { job != null && job in cancelledJobs }
            if (cancelled()) throw LookupCancelled()
            val service = ServiceList.YouTube
            val info = PlaylistInfo.getInfo(service, url)
            out.put("title", info.name)
            // A Mix the app didn't recognise still gets a Mix's limits.
            val mix = limit != null || isMixList(info.id)
            val max = limit ?: if (mix) MIX_BATCH else 5000
            var next: Page? = info.nextPage
            val first = ListPage(info.relatedItems.map { it.url to it.name }, next != null)
            val songs = collectSongs(
                first,
                more = {
                    val page = next?.let { PlaylistInfo.getMoreItems(service, url, it) }
                    next = page?.takeIf { it.hasNextPage() }?.nextPage
                    ListPage(page?.items.orEmpty().map { it.url to it.name }, next != null)
                },
                max = max,
                deadlineMs = if (mix) started + MIX_LOOKUP_MS else null,
                now = System::currentTimeMillis,
                cancelled = cancelled,
            )
            for ((u, t) in songs) entries.put(JSObject().put("url", u).put("title", t))
        } finally {
            currentJob.remove()
            if (job != null) {
                cancelledJobs.remove(job)
                runningCalls.remove(job)
            }
        }
        out.put("entries", entries)
        return out
    }

    /** The best M4A (AAC) audio stream of one video. */
    fun stream(url: String): JSObject {
        init()
        val info = StreamInfo.getInfo(ServiceList.YouTube, url)
        // The audio engine (symphonia) plays AAC in M4A but not Opus, so M4A only.
        val candidates = info.audioStreams.filter {
            it.isUrl && it.deliveryMethod == DeliveryMethod.PROGRESSIVE_HTTP && it.format == MediaFormat.M4A
        }
        // Prefer the original language track over dubbed ones.
        val best = candidates
            .sortedWith(compareBy<AudioStream>({ trackRank(it) }, { -it.averageBitrate }))
            .firstOrNull()
            ?: throw IllegalStateException("This video has no M4A audio we can download.")
        val audioUrl = best.content

        val headers = JSArray()
        when {
            YoutubeParsingHelper.isVisionOsStreamingUrl(audioUrl) ->
                headers.put(JSArray().put("User-Agent").put(YoutubeParsingHelper.getVisionOsUserAgent(null)))
            YoutubeParsingHelper.isWebStreamingUrl(audioUrl) -> {
                headers.put(JSArray().put("User-Agent").put(BROWSER_UA))
                headers.put(JSArray().put("Origin").put("https://www.youtube.com"))
                headers.put(JSArray().put("Referer").put("https://www.youtube.com/"))
            }
        }

        // Biggest thumbnail up to 720p (covers are shown small).
        val thumb = info.thumbnails
            .filter { it.height <= 720 }
            .maxByOrNull { it.height }
            ?: info.thumbnails.maxByOrNull { it.height }

        val out = JSObject()
        out.put("id", info.id)
        out.put("title", info.name)
        out.put("artist", info.uploaderName ?: "")
        out.put("duration", info.duration.toDouble())
        out.put("audioUrl", audioUrl)
        out.put("ext", "m4a")
        out.put("headers", headers)
        thumb?.let { out.put("thumbUrl", it.url) }
        best.itagItem?.contentLength?.takeIf { it > 0 }?.let { out.put("contentLength", it) }
        return out
    }

    private fun trackRank(s: AudioStream): Int = when (s.audioTrackType) {
        null, AudioTrackType.ORIGINAL -> 0
        else -> 1
    }
}

/** NewPipe Extractor's HTTP calls, done with OkHttp. */
private class OkHttpDownloader(private val client: OkHttpClient) : Downloader() {
    override fun execute(request: Request): Response {
        val body = request.dataToSend()?.toRequestBody()
        val builder = okhttp3.Request.Builder()
            .url(request.url())
            .method(request.httpMethod(), body)
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0")
        for ((name, values) in request.headers()) {
            builder.removeHeader(name)
            for (v in values) builder.addHeader(name, v)
        }
        val call = client.newCall(builder.build())
        val job = YouTube.currentJob.get()
        if (job != null) YouTube.track(job, call)
        try {
            return fetch(call)
        } finally {
            if (job != null) YouTube.untrack(job, call)
        }
    }

    private fun fetch(call: Call): Response {
        val request = call.request()
        call.execute().use { resp ->
            if (resp.code == 429) {
                throw ReCaptchaException("YouTube is asking for a captcha (too many requests). Try again later.", request.url.toString())
            }
            return Response(
                resp.code,
                resp.message,
                resp.headers.toMultimap(),
                resp.body.string(),
                resp.request.url.toString(),
            )
        }
    }
}
