package io.github.nathanielinman.switchyard.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Stable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.nathanielinman.switchyard.LocalColors
import io.github.nathanielinman.switchyard.Screen
import io.github.nathanielinman.switchyard.Shapes
import io.github.nathanielinman.switchyard.Type
import io.github.nathanielinman.switchyard.UiState
import io.github.nathanielinman.switchyard.approx
import io.github.nathanielinman.switchyard.onHub
import kotlinx.coroutines.flow.StateFlow

@Stable
interface ViewerActions {
    fun onTab(id: String)
    fun onOpenTask(id: String?)
    fun onOpenLog(id: String, title: String? = null, run: Long? = null)
    fun onCloseLog()
    fun onToggleLogFollow()
    fun onOpenRunStrip(id: String, label: String)
    fun onCloseRunStrip()
    fun onRefreshHistory()
    fun onToggleWatchJob(id: String, label: String)
    fun onToggleWatchLine()
    fun onShowPeers(show: Boolean)
    fun onPinPeer(url: String?)
    fun onRemovePeer(url: String)
    fun onPairLink(link: String, done: (String?) -> Unit)

    companion object {
        val none = object : ViewerActions {
            override fun onTab(id: String) {}
            override fun onOpenTask(id: String?) {}
            override fun onOpenLog(id: String, title: String?, run: Long?) {}
            override fun onCloseLog() {}
            override fun onToggleLogFollow() {}
            override fun onOpenRunStrip(id: String, label: String) {}
            override fun onCloseRunStrip() {}
            override fun onRefreshHistory() {}
            override fun onToggleWatchJob(id: String, label: String) {}
            override fun onToggleWatchLine() {}
            override fun onShowPeers(show: Boolean) {}
            override fun onPinPeer(url: String?) {}
            override fun onRemovePeer(url: String) {}
            override fun onPairLink(link: String, done: (String?) -> Unit) {}
        }
    }
}

private data class TabDef(val id: String, val label: String)

private val TABS = listOf(
    TabDef("live", "Live"),
    TabDef("tasks", "Tasks"),
    TabDef("history", "History"),
    TabDef("fleet", "Fleet"),
)

private val BRAND_STYLE = Type.small.copy(letterSpacing = 2.4.sp, fontWeight = androidx.compose.ui.text.font.FontWeight.Bold)

@Composable
fun Shell(
    state: UiState,
    screen: Screen,
    actions: ViewerActions,
    clockNow: StateFlow<Double>? = null,
) {
    val c = LocalColors.current
    val failedCount = remember(screen.needs) { screen.needs.count { it.kind == "failed" } }
    val hub = state.activePeer?.url
    val watched = remember(state.watchedJobs, hub) { state.watchedJobs.onHub(hub) }
    val downProbes = remember(screen.monitors) {
        screen.monitors.sumOf { g -> if (g.unreachable == null) g.probes.count { it.status == "down" } else 0 }
    }

    Box(Modifier.fillMaxSize().background(c.panel)) {
        Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
            // Top bar
            Column(Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 10.dp, bottom = 6.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    SignalLamp(screen.lamp.state)
                    T("SWITCHYARD", BRAND_STYLE, c.bright, bold = true)
                    Spacer(Modifier.weight(1f))
                    if (screen.readOnly) {
                        Chip("demo", c.violet)
                    }
                    val hubName = state.activePeer?.displayName ?: screen.machine
                    Box(
                        Modifier.clip(Shapes.r8).background(c.well)
                            .border(1.dp, c.border, Shapes.r8)
                            .clickable { actions.onShowPeers(true) }
                            .padding(horizontal = 8.dp, vertical = 3.dp),
                    ) {
                        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(5.dp)) {
                            Dot(if (state.problem != null) c.warn else c.ok, 6.dp)
                            T("via $hubName", Type.tiny, c.bright, lines = 1)
                        }
                    }
                }
                val sub = when {
                    screen.headline.active > 0 || screen.headline.queued > 0 -> {
                        val parts = buildList {
                            add("${screen.headline.active} running")
                            if (screen.headline.queued > 0) add("${screen.headline.queued} waiting")
                            if (screen.headline.clearsIn > 0) add("clears ~${approx(screen.headline.clearsIn)}")
                        }
                        parts.joinToString(" · ")
                    }
                    failedCount > 0 -> "$failedCount failed · ${screen.tasks.size} tasks"
                    else -> screen.headline.idleSummary.ifBlank { "${screen.machines.size} machines · read-only" }
                }
                T(sub, Type.small, c.dim, Modifier.padding(top = 4.dp), lines = 1)
                if (state.offlinePeers.isNotEmpty() || state.problem != null) {
                    val banner = buildList {
                        if (state.offlinePeers.isNotEmpty()) add("offline: ${state.offlinePeers.joinToString(", ")}")
                        state.problem?.let(::add)
                    }.joinToString(" · ")
                    T(banner, Type.tiny, c.warn, Modifier.padding(top = 3.dp), lines = 1)
                }
            }

            // Main content
            Box(Modifier.weight(1f)) {
                when (state.tab) {
                    "live" -> LiveView(screen, watched, state.watchLine, actions, clockNow)
                    "tasks" -> TasksView(screen, watched, actions)
                    "history" -> HistoryView(state.history, state.historyLoading, state.historyError, actions)
                    "fleet" -> FleetView(state, screen, actions)
                    else -> LiveView(screen, watched, state.watchLine, actions, clockNow)
                }
            }

            // Bottom tabs
            Row(
                Modifier.fillMaxWidth().background(c.well).padding(horizontal = 8.dp, vertical = 8.dp),
                horizontalArrangement = Arrangement.SpaceEvenly,
            ) {
                TABS.forEach { t ->
                    val on = state.tab == t.id
                    val badge = when (t.id) {
                        "live" -> failedCount
                        "fleet" -> downProbes
                        else -> 0
                    }
                    Row(
                        Modifier.clip(Shapes.r14)
                            .background(if (on) c.accent else c.well)
                            .clickable { actions.onTab(t.id) }
                            .padding(horizontal = 12.dp, vertical = 7.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        T(t.label, Type.small, if (on) c.well else c.fg, bold = on, lines = 1)
                        if (badge > 0) {
                            T(badge.toString(), Type.tiny, if (on) c.well else c.bad, bold = true)
                        }
                    }
                }
            }
        }

        // Modal sheets
        val openTask = state.openTaskId?.let { screen.task(it) }
        if (openTask != null) {
            Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                TaskSheet(openTask, screen.now, watched.containsKey(openTask.id), actions)
            }
        }
        val strip = state.runStrip
        if (strip != null) {
            Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                RunStripSheet(strip, screen.now, actions)
            }
        }
        val log = state.logSheet
        if (log != null) {
            Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                LogSheet(log, state.watchedJobs.onHub(log.hub ?: hub).containsKey(log.id), actions)
            }
        }
        if (state.showPeersSheet) {
            Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing)) {
                PeersSheet(state, actions)
            }
        }
    }
}
