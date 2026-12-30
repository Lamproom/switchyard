package io.github.nathanielinman.switchyard.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.nathanielinman.switchyard.LocalColors
import io.github.nathanielinman.switchyard.MachineLine
import io.github.nathanielinman.switchyard.MonitorGroupLine
import io.github.nathanielinman.switchyard.Screen
import io.github.nathanielinman.switchyard.Shapes
import io.github.nathanielinman.switchyard.Type
import io.github.nathanielinman.switchyard.UiState
import kotlin.math.roundToLong

@Composable
fun FleetView(
    state: UiState,
    screen: Screen,
    actions: ViewerActions,
) {
    val c = LocalColors.current
    LazyColumn(
        Modifier.fillMaxSize(),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 10.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        item {
            Row(
                Modifier.fillMaxWidth().padding(top = 6.dp, bottom = 2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                T("MACHINES (${screen.machines.size})", Type.sectionLabel, c.dim, bold = true, lines = 1)
                Box(
                    Modifier.clip(Shapes.r8).background(c.tile)
                        .border(1.dp, c.border, Shapes.r8)
                        .clickable { actions.onShowPeers(true) }
                        .padding(horizontal = 10.dp, vertical = 5.dp),
                ) {
                    T("Paired hubs (${state.peers.size})", Type.tiny, c.accent, bold = true)
                }
            }
        }
        items(screen.machines, key = { "m-${it.name}" }, contentType = { "machine" }) { m ->
            MachineCard(m)
        }

        if (screen.monitors.isNotEmpty()) {
            item(contentType = "section") { SectionHead("Monitors", "${screen.monitors.sumOf { it.probes.size }} probes") }
            items(screen.monitors, key = { "mon-${it.machine}" }, contentType = { "monitor" }) { group ->
                MonitorGroupCard(group)
            }
        }
        item { Spacer(Modifier.height(12.dp)) }
    }
}

@Composable
private fun MachineCard(m: MachineLine) {
    val c = LocalColors.current
    val down = m.state == "down"
    CardBox(borderColor = if (down) c.border else if (m.lamp == "red") c.bad.copy(alpha = 0.65f) else c.border) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Dot(c.lamp(if (down) "grey" else m.lamp), 8.dp)
            T(m.name, Type.title, if (down) c.dim else c.bright, bold = true)
            if (m.here) Chip("hub", c.accent)
            Spacer(Modifier.weight(1f))
            m.battery?.let { b ->
                val bolt = if (b.charging) " +" else ""
                Chip("${b.percent}%$bolt", if (b.percent <= 20 && !b.charging) c.bad else c.ok)
            }
        }
        T(m.linkWords, Type.tiny, if (down) c.dim else c.fg)
        val counts = buildList {
            add("${m.tasksCount} ${if (m.tasksCount == 1) "task" else "tasks"}")
            if (m.runningCount > 0) add("${m.runningCount} running")
            if (m.failingCount > 0) add("${m.failingCount} failed")
            if (m.probesUp + m.probesDown + m.probesHeld > 0) {
                add("${m.probesUp} ${if (m.probesUp == 1) "probe" else "probes"} up")
                if (m.probesDown > 0) add("${m.probesDown} down")
                if (m.probesHeld > 0) add("${m.probesHeld} held")
            }
        }.joinToString(" · ")
        T(counts, Type.small, c.dim)
        m.healthLevel?.let { lvl ->
            val col = when (lvl) {
                "act" -> c.bad
                "heads-up", "warn", "watch" -> c.warn
                else -> c.ok
            }
            val reason = m.healthReasons.take(2).joinToString(" · ")
            T(if (reason.isNotBlank()) "health: $lvl ($reason)" else "health: $lvl", Type.tiny, col)
        }
    }
}

@Composable
private fun MonitorGroupCard(group: MonitorGroupLine) {
    val c = LocalColors.current
    val down = group.unreachable != null
    CardBox(borderColor = if (down) c.border else c.border) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceBetween) {
            T(group.machine, Type.body, if (down) c.dim else c.bright, bold = true)
            if (group.linkWords.isNotBlank()) T(group.linkWords, Type.tiny, c.dim, lines = 1)
        }
        group.probes.forEachIndexed { idx, p ->
            val col = c.lamp(if (down) "grey" else p.status)
            Row(
                Modifier.fillMaxWidth().padding(vertical = 3.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Dot(col, 6.dp)
                Column(Modifier.weight(1f)) {
                    T(p.label, Type.small, if (down) c.dim else c.bright, lines = 1)
                    T(p.line, Type.tiny, if (p.status == "down" && !down) c.bad else c.dim, lines = 1)
                }
                p.ms?.let { ms ->
                    T("${ms.roundToLong()}ms", Type.tiny, c.dim)
                }
            }
            if (idx < group.probes.lastIndex) {
                Box(Modifier.fillMaxWidth().height(1.dp).background(c.border.copy(alpha = 0.4f)))
            }
        }
    }
}
