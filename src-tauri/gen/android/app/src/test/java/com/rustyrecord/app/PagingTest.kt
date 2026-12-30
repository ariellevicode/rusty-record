package com.rustyrecord.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class PagingTest {
    private fun page(vararg ids: String, more: Boolean = true) = ListPage(ids.map { it to "T $it" }, more)

    @Test
    fun stopsAtTheLimit() {
        var n = 0
        val songs = collectSongs(page("a", "b"), { n++; page("c$n", "d$n") }, max = 5, deadlineMs = null, now = { 0 }, cancelled = { false })
        assertEquals(listOf("a", "b", "c1", "d1", "c2"), songs.map { it.first })
    }

    @Test
    fun stopsWhenAPageBringsNothingNew() {
        // A Mix going round in circles, even with no limit set.
        var calls = 0
        val songs = collectSongs(page("a", "b"), { calls++; page("b", "a") }, max = 5000, deadlineMs = null, now = { 0 }, cancelled = { false })
        assertEquals(listOf("a", "b"), songs.map { it.first })
        assertEquals(1, calls)
    }

    @Test
    fun stopsAtTheDeadlineWithWhatItHas() {
        // Each page takes 25 s: after the minute it stops asking for more.
        var clock = 0L
        var n = 0
        val songs = collectSongs(
            page("a"),
            { clock += 25_000; n++; page("p$n") },
            max = 50,
            deadlineMs = 60_000,
            now = { clock },
            cancelled = { false },
        )
        assertEquals(listOf("a", "p1", "p2", "p3"), songs.map { it.first })
        assertEquals(75_000L, clock)
    }

    @Test
    fun theDeadlineCountsTheFirstPage() {
        // The first page alone took past the minute: no more pages.
        var calls = 0
        val songs = collectSongs(page("a"), { calls++; page("b") }, max = 50, deadlineMs = 60_000, now = { 61_000 }, cancelled = { false })
        assertEquals(listOf("a"), songs.map { it.first })
        assertEquals(0, calls)
    }

    @Test
    fun cancelStopsIt() {
        var cancelled = false
        var calls = 0
        assertThrows(LookupCancelled::class.java) {
            collectSongs(page("a"), { calls++; cancelled = true; page("b") }, max = 50, deadlineMs = null, now = { 0 }, cancelled = { cancelled })
        }
        assertEquals(1, calls)
    }

    @Test
    fun mixIds() {
        assertEquals(true, isMixList("RDdQw4w9WgXcQ"))
        assertEquals(true, isMixList("RDAMVMdQw4w9WgXcQ"))
        assertEquals(false, isMixList("RDCLAK5uy_abc"))
        assertEquals(false, isMixList("PL123"))
        assertEquals(false, isMixList(null))
    }
}
