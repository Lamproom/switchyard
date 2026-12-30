package io.github.nathanielinman.switchyard

import android.app.Application
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class RunWatchServiceTest {
    /** Android crashes an app whose service was started for the foreground and never went there. */
    @Test
    fun startedForARunThatHasEndedByThenItStillGoesToTheForeground() {
        val service = Robolectric.buildService(RunWatchService::class.java).create().startCommand(0, 1).get()
        assertNotNull(shadowOf(service).lastForegroundNotification)
    }

    @Test
    fun aTaskOfTheSameNameIsWatchedOnTwoHubs() {
        val app = RuntimeEnvironment.getApplication()
        val on = { hub: String -> WatchedMeta("web", "web", since = 1.0, peerUrl = "https://$hub:8447") }
        // As an app from before 0.17.2 kept it, by the task alone.
        val before = """{"web":{"id":"web","label":"web","since":1.0,"peerUrl":"https://desk:8447"}}"""
        app.getSharedPreferences("switchyard", 0).edit().putString("watched_jobs", before).commit()
        Store.addWatch(app, on("nas"))
        assertTrue(Store.claimFinishedWatch(app, on("nas").key))
        assertEquals(listOf(on("desk")), Store.watchedJobs(app).values.toList())
        assertTrue(Store.claimFinishedWatch(app, on("desk").key))
    }
}
