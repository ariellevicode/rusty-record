package com.rustyrecord.app

/** One page of a playlist: its songs as (url, title), and whether more follow. */
class ListPage(val items: List<Pair<String, String>>, val hasMore: Boolean)

/** The lookup was cancelled from the app. */
class LookupCancelled : RuntimeException("Cancelled")

/**
 * Pages through a playlist, keeping each song once. Stops at [max] songs,
 * when a page brings nothing new (a Mix going round in circles), or, when
 * [deadlineMs] is set, once that time has passed (with whatever was found).
 * Throws [LookupCancelled] as soon as [cancelled] says so.
 *
 * Plain Kotlin, no Android or NewPipe, so it's tested on the JVM
 * (src/test/.../PagingTest.kt).
 */
fun collectSongs(
    first: ListPage,
    more: () -> ListPage,
    max: Int,
    deadlineMs: Long?,
    now: () -> Long,
    cancelled: () -> Boolean,
): List<Pair<String, String>> {
    val seen = HashSet<String>()
    val out = ArrayList<Pair<String, String>>()
    var page = first
    while (true) {
        if (cancelled()) throw LookupCancelled()
        var added = 0
        for (item in page.items) {
            if (out.size >= max) break
            if (!seen.add(item.first)) continue
            out.add(item)
            added++
        }
        if (!page.hasMore || out.size >= max) break
        // Not the first page, and nothing new: it's repeating itself.
        if (page !== first && added == 0) break
        if (deadlineMs != null && now() > deadlineMs) break
        page = more()
    }
    if (cancelled()) throw LookupCancelled()
    return out
}

/** A YouTube Mix list id (RDCLAK… are YouTube Music's real playlists). */
fun isMixList(id: String?): Boolean = id != null && id.startsWith("RD") && !id.startsWith("RDCLAK")
