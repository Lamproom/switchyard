package io.github.nathanielinman.switchyard

import android.app.Application
import org.junit.Assert.assertNotNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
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
}
