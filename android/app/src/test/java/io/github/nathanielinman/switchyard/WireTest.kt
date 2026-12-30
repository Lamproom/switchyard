package io.github.nathanielinman.switchyard

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class WireTest {
    @Test
    fun decodesAllDemoFixtures() {
        val s = Fixtures.screen
        assertEquals(WIRE, s.wire)
        assertEquals(3, s.depots.size)
        assertEquals(4, s.machines.size)
        assertTrue(s.needs.any { it.id == "atlas-deploy" && it.kind == "failed" })

        val g = Fixtures.glance
        assertEquals(2, g.activeCount)
        assertEquals(1, g.queuedCount)

        val h = Fixtures.history
        assertTrue(h.records.isNotEmpty())
        assertTrue(h.days.isNotEmpty())

        val l = Fixtures.log
        assertEquals("atlas-deploy", l.id)
        assertNotNull(l.errorLine)
    }

    @Test
    fun parsesPairLinkWithName() {
        val tok = "a".repeat(64)
        val link = "switchyard://pair?url=https%3A%2F%2Fbroker.frosty.house%3A8447&token=$tok&name=frostyarch"
        val ep = PeerEndpoint.parse(link)
        assertNotNull(ep)
        assertEquals("https://broker.frosty.house:8447", ep!!.url)
        assertEquals(tok, ep.token)
        assertEquals("frostyarch", ep.displayName)
        assertNull(PeerEndpoint.parse("switchyard://pair?url=ftp://bad&token=$tok"))
        assertNull(PeerEndpoint.parse("switchyard://pair?url=https://ok&token=short"))
    }

    @Test
    fun ordersPreferredPeerFirst() {
        val a = PeerEndpoint("https://a:8447", "a".repeat(32), "a")
        val b = PeerEndpoint("https://b:8447", "b".repeat(32), "b")
        val c = PeerEndpoint("https://c:8447", "c".repeat(32), "c")
        assertEquals(listOf(a, b, c), orderedPeers(listOf(a, b, c), null))
        assertEquals(listOf(b, a, c), orderedPeers(listOf(a, b, c), b.url))
        assertEquals(listOf(a, b, c), orderedPeers(listOf(a, b, c), "https://missing:8447"))
    }

    @Test
    fun detectsFinishedExecFromRecentRuns() {
        val screen = Fixtures.screen.copy(
            recent = listOf(
                LineRun(
                    task = "exec.lanternfall.godot-export",
                    label = "lanternfall · godot export",
                    place = "forge",
                    asked = 100.0,
                    started = 110.0,
                    ended = 200.0,
                    outcome = "ok",
                    code = 0,
                ),
            ),
        )
        val watched = mapOf(
            "exec.lanternfall.godot-export" to WatchedMeta(
                id = "exec.lanternfall.godot-export",
                label = "godot export",
                since = 150.0,
            ),
        )
        val finished = detectFinishedJobs(watched, screen)
        assertEquals(1, finished.size)
        assertTrue(finished[0].ok)
        assertEquals("godot export", finished[0].label)
        assertTrue(finished[0].detail.contains("forge"))

        // The same name on another hub is another run, and one stopped by hand has not failed.
        val onDesk = watched.mapValues { it.value.copy(peerUrl = "https://desk:8447") }
        assertTrue(detectFinishedJobs(onDesk, screen, "https://nas:8447").isEmpty())
        assertEquals(1, detectFinishedJobs(onDesk, screen, "https://desk:8447").size)
        val stopped = screen.copy(recent = screen.recent.map { it.copy(outcome = "stopped", code = 143) })
        assertEquals("Stopped: godot export", detectFinishedJobs(watched, stopped)[0].title)
    }

    @Test
    fun aRunTakenOffTheQueueNeverRan() {
        fun screen(phase: String, since: Double, last: LastRun?) = Fixtures.screen.copy(
            recent = emptyList(),
            tasks = listOf(TaskLine(id = "web", label = "web", phase = phase, active = phase == "queued" || phase == "running", since = since, last = last)),
        )
        val queued = mapOf("web" to WatchedMeta("web", "web", since = 150.0, started = false))
        val before = LastRun(outcome = "ok", at = 90.0)
        assertTrue(detectFinishedJobs(queued, screen("queued", 140.0, before)).isEmpty())
        // How the task stands is how the run before ended.
        for (left in listOf(screen("idle", 160.0, before), screen("failed", 90.0, before.copy(outcome = "failed")))) {
            assertEquals("Taken off the queue: web", detectFinishedJobs(queued, left)[0].title)
        }
        assertEquals("Done: web", detectFinishedJobs(queued, screen("idle", 170.0, LastRun(outcome = "ok", at = 170.0)))[0].title)
        assertEquals(setOf("web"), startedJobs(queued, screen("running", 155.0, before)))
        // Queued again right after it failed: that end is not the watched run's.
        val again = screen("queued", 150.0, before).copy(recent = listOf(LineRun(task = "web", ended = 149.0, outcome = "failed", code = 1)))
        assertTrue(detectFinishedJobs(queued, again).isEmpty())
        // One that began and was stopped by hand, over a failure that is still red.
        val began = mapOf("web" to WatchedMeta("web", "web", since = 150.0))
        val stopped = screen("failed", 90.0, LastRun(outcome = "stopped", at = 170.0))
        assertEquals("Stopped: web", detectFinishedJobs(began, stopped)[0].title)
    }
}
