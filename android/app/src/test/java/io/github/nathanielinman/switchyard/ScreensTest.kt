package io.github.nathanielinman.switchyard

import androidx.compose.runtime.Composable
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import com.github.takahirom.roborazzi.captureRoboImage
import io.github.nathanielinman.switchyard.ui.Shell
import io.github.nathanielinman.switchyard.ui.ViewerActions
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], qualifiers = "w412dp-h892dp-xhdpi")
class ScreensTest {
    @get:Rule
    val compose = createComposeRule()

    private val screen = Fixtures.screen
    private val peer = PeerEndpoint("https://desk.example.lan:8447", "a".repeat(64), "desk")

    private fun shot(name: String, content: @Composable () -> Unit) {
        compose.setContent {
            SwitchyardTheme(Colors.from(screen.palette)) { content() }
        }
        compose.waitForIdle()
        compose.onRoot().captureRoboImage("../../docs/assets/screens/android/$name.png")
    }

    private fun baseState(tab: String) = UiState(
        peers = listOf(peer),
        activePeer = peer,
        screen = screen,
        tab = tab,
        history = Fixtures.history,
        historyRev = screen.historyRev,
    )

    @Test
    fun live() = shot("live") {
        Shell(baseState("live"), screen, ViewerActions.none)
    }

    @Test
    fun tasks() = shot("tasks") {
        Shell(baseState("tasks"), screen, ViewerActions.none)
    }

    @Test
    fun history() = shot("history") {
        Shell(baseState("history"), screen, ViewerActions.none)
    }

    @Test
    fun fleet() = shot("fleet") {
        Shell(baseState("fleet"), screen, ViewerActions.none)
    }

    @Test
    fun log() = shot("log") {
        val log = Fixtures.log
        Shell(
            baseState("live").copy(
                logSheet = LogSheetState(
                    id = log.id,
                    title = "atlas deploy",
                    reply = log,
                    text = log.text,
                    follow = false,
                    loading = false,
                ),
            ),
            screen,
            ViewerActions.none,
        )
    }

    @Test
    fun pair() = shot("pair") {
        PairScreen(null)
    }

    @Test
    fun confirmPairShowsFailoverNotice() {
        compose.setContent {
            SwitchyardTheme(Colors.from(screen.palette)) {
                ConfirmPair(
                    proposed = PeerEndpoint("https://anvil.example.lan:8447", "b".repeat(64), "anvil"),
                    existing = listOf(peer),
                    onPair = {},
                    onDismiss = {},
                )
            }
        }
        compose.onNodeWithText("Pair with anvil?").assertExists()
        compose.onNodeWithText("Added alongside 1 existing hub for automatic failover.").assertExists()
    }
}
