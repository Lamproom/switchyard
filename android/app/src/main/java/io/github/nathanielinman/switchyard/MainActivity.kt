package io.github.nathanielinman.switchyard

import android.Manifest
import android.app.Application
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import io.github.nathanielinman.switchyard.ui.Dot
import io.github.nathanielinman.switchyard.ui.PeersSheet
import io.github.nathanielinman.switchyard.ui.Shell
import io.github.nathanielinman.switchyard.ui.T
import io.github.nathanielinman.switchyard.ui.ViewerActions
import kotlinx.coroutines.launch

class SwitchyardApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Notices.channels(this)
        if (Store.peers(this).isNotEmpty()) Watch.schedule(this)
    }
}

class MainActivity : ComponentActivity() {
    private val model: Model by viewModels()

    private fun viewerActions() = object : ViewerActions {
        override fun onTab(id: String) = model.tab(id)
        override fun onOpenTask(id: String?) = model.openTask(id)
        override fun onOpenLog(id: String, title: String?, run: Long?) = model.openLog(id, title, run)
        override fun onCloseLog() = model.closeLog()
        override fun onToggleLogFollow() = model.toggleLogFollow()
        override fun onOpenRunStrip(id: String, label: String) = model.openRunStrip(id, label)
        override fun onCloseRunStrip() = model.closeRunStrip()
        override fun onRefreshHistory() = model.loadHistory()
        override fun onToggleWatchJob(id: String, label: String) = model.toggleWatchJob(id, label)
        override fun onToggleWatchLine() = model.toggleWatchLine()
        override fun onShowPeers(show: Boolean) = model.showPeers(show)
        override fun onPinPeer(url: String?) = model.setPreferredPeer(url)
        override fun onRemovePeer(url: String) = model.removePeer(url)
        override fun onPairLink(link: String, done: (String?) -> Unit) = model.pair(link, done)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) handle(intent)
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) { model.follow() }
        }
        setContent {
            val st by model.state.collectAsStateWithLifecycle()
            val screen = st.screen
            val proposed = st.proposed
            val actions = remember { viewerActions() }
            val colors = remember(screen?.palette) {
                if (screen != null) Colors.from(screen.palette) else Colors.default
            }
            SwitchyardTheme(colors) {
                when {
                    proposed != null -> ConfirmPair(
                        proposed = proposed,
                        existing = st.peers,
                        onPair = { done -> model.pair(proposed, done) },
                        onDismiss = model::dismissProposal,
                    )
                    st.peers.isEmpty() -> PairScreen(model = model, initialProblem = st.problem)
                    screen == null && st.showPeersSheet -> Box(
                        Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing),
                    ) {
                        PeersSheet(st, actions)
                    }
                    screen == null -> Waiting(st.problem, st.peers.size) { model.showPeers(true) }
                    else -> Shell(state = st, screen = screen, clockNow = model.clockNow, actions = actions)
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handle(intent)
    }

    override fun onStart() {
        super.onStart()
        model.refreshStateFromPrefs()
        FleetFeed.nudge(this)
        // What is watched outlives its service: a restart of the phone or an
        // update of the app ends that, and nothing else starts it again.
        if (Store.watchedJobs(this).isNotEmpty() || Store.watchLine(this)) RunWatchService.sync(this)
        // Before Android 13 notices need no permission, and asking for it is refused.
        if (Build.VERSION.SDK_INT >= 33 && Store.peers(this).isNotEmpty() && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
        }
    }

    private fun handle(intent: Intent?) {
        intent ?: return
        intent.data?.toString()?.takeIf { it.startsWith("switchyard://pair") }?.let(model::propose)
        intent.getStringExtra(Notices.EXTRA_LOG_TASK)?.let {
            model.openLog(it, title = intent.getStringExtra(Notices.EXTRA_LOG_TITLE), hub = intent.getStringExtra(Notices.EXTRA_LOG_HUB))
        }
        setIntent(Intent(this, MainActivity::class.java))
    }
}

@Composable
private fun Waiting(problem: String?, peerCount: Int, onManage: () -> Unit) {
    val c = LocalColors.current
    Box(
        Modifier.fillMaxSize().background(c.panel).windowInsetsPadding(WindowInsets.safeDrawing).padding(24.dp),
        contentAlignment = Alignment.Center,
    ) {
        Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Dot(if (problem != null) c.bad else c.warn, 10.dp)
            T(problem ?: "Connecting to $peerCount paired hub${if (peerCount == 1) "" else "s"}…", Type.body, if (problem != null) c.bad else c.dim)
            Box(
                Modifier.clip(RoundedCornerShape(8.dp)).border(1.dp, c.border, RoundedCornerShape(8.dp))
                    .clickable(onClick = onManage).padding(horizontal = 14.dp, vertical = 8.dp),
            ) {
                T("Manage hubs", Type.small, c.fg)
            }
        }
    }
}

@Composable
fun ConfirmPair(
    proposed: PeerEndpoint,
    existing: List<PeerEndpoint>,
    onPair: ((String?) -> Unit) -> Unit,
    onDismiss: () -> Unit,
) {
    val c = LocalColors.current
    var problem by remember(proposed) { mutableStateOf<String?>(null) }
    var busy by remember(proposed) { mutableStateOf(false) }
    val replacing = existing.any { it.url == proposed.url }
    BackHandler(onBack = onDismiss)
    Column(
        Modifier.fillMaxSize().background(c.panel).windowInsetsPadding(WindowInsets.safeDrawing).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        T("SWITCHYARD", Type.small.copy(letterSpacing = 3.sp), c.bright, bold = true)
        T("Pair with ${proposed.displayName}?", Type.headline, c.bright)
        T(
            "This phone will read Switchyard status, live build progress, history and logs from ${proposed.host}. Read-only: it cannot start or stop jobs.",
            Type.body,
            c.fg,
        )
        if (replacing) {
            T("This updates the token for ${proposed.host}.", Type.small, c.warn)
        } else if (existing.isNotEmpty()) {
            T("Added alongside ${existing.size} existing hub${if (existing.size == 1) "" else "s"} for automatic failover.", Type.small, c.ok)
        }
        if (proposed.plain) {
            T("Plain HTTP: anyone on this network can read traffic.", Type.small, c.warn)
        }
        problem?.let { T(it, Type.body, c.bad) }
        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            Box(
                Modifier.clip(RoundedCornerShape(10.dp)).background(c.accent)
                    .clickable(enabled = !busy) { busy = true; onPair { problem = it; busy = false } }
                    .padding(horizontal = 18.dp, vertical = 11.dp),
            ) { T(if (busy) "Pairing…" else "Pair", Type.title, c.well, bold = true) }
            Box(
                Modifier.clip(RoundedCornerShape(10.dp)).border(1.dp, c.border, RoundedCornerShape(10.dp))
                    .clickable(onClick = onDismiss).padding(horizontal = 18.dp, vertical = 11.dp),
            ) { T("Not now", Type.title, c.fg) }
        }
    }
}

@Composable
fun PairScreen(model: Model?, initialProblem: String? = null) {
    val c = LocalColors.current
    var link by remember { mutableStateOf("") }
    var problem by remember { mutableStateOf(initialProblem) }
    var busy by remember { mutableStateOf(false) }
    Column(
        Modifier.fillMaxSize().background(c.panel).windowInsetsPadding(WindowInsets.safeDrawing).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        T("SWITCHYARD", Type.small.copy(letterSpacing = 3.sp), c.bright, bold = true)
        T("Pair with a hub", Type.headline, c.bright)
        T(
            "Run yard serve on a machine in your fleet, then yard pair. Scan its QR code or paste the link below. You can pair multiple hubs for automatic failover.",
            Type.body,
            c.fg,
        )
        Box(
            Modifier.fillMaxWidth().clip(RoundedCornerShape(10.dp)).background(c.tile)
                .border(1.dp, c.border, RoundedCornerShape(10.dp)).padding(12.dp),
        ) {
            if (link.isEmpty()) T("switchyard://pair?url=…&token=…", Type.body, c.dim)
            BasicTextField(
                value = link,
                onValueChange = { link = it },
                textStyle = Type.body.copy(color = c.bright),
                cursorBrush = SolidColor(c.accent),
                modifier = Modifier.fillMaxWidth(),
            )
        }
        problem?.let { T(it, Type.body, c.bad) }
        Box(
            Modifier.clip(RoundedCornerShape(10.dp)).background(c.accent)
                .clickable(enabled = !busy) {
                    busy = true
                    model?.pair(link) { err -> problem = err; busy = false }
                }
                .padding(horizontal = 18.dp, vertical = 11.dp),
        ) { T(if (busy) "Pairing…" else "Pair", Type.title, c.well, bold = true) }
        T(
            "Read-only viewer: shows live builds, places, history, logs and probes. No control actions leave this phone.",
            Type.small,
            c.dim,
        )
    }
}
