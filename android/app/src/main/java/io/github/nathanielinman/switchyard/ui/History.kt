package io.github.nathanielinman.switchyard.ui

import androidx.compose.foundation.background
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
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.unit.dp
import io.github.nathanielinman.switchyard.Episode
import io.github.nathanielinman.switchyard.HistoryData
import io.github.nathanielinman.switchyard.LocalColors
import io.github.nathanielinman.switchyard.Shapes
import io.github.nathanielinman.switchyard.Type
import io.github.nathanielinman.switchyard.approx

@Composable
fun HistoryView(
    history: HistoryData?,
    loading: Boolean,
    error: String?,
    actions: ViewerActions,
) {
    val c = LocalColors.current
    if (history == null) {
        Box(Modifier.fillMaxSize().padding(24.dp), contentAlignment = Alignment.Center) {
            Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                T(
                    when {
                        error != null -> error
                        loading -> "Loading history…"
                        else -> "No history loaded yet"
                    },
                    Type.body,
                    if (error != null) c.bad else c.dim,
                )
                if (error != null) {
                    Box(
                        Modifier.clip(RoundedCornerShape(8.dp)).background(c.tile)
                            .clickable(onClick = actions::onRefreshHistory)
                            .padding(horizontal = 12.dp, vertical = 7.dp),
                    ) { T("Retry", Type.small, c.bright) }
                }
            }
        }
        return
    }

    val w = history.week
    LazyColumn(
        Modifier.fillMaxSize(),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 10.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        // Week summary grid
        item {
            SectionHead("This week", if (loading) "refreshing…" else "${w.runs} runs")
            Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                StatTile("Building", approx(w.buildingSecs), c.warn, Modifier.weight(1f))
                StatTile("Waiting", approx(w.waitingSecs), c.accent, Modifier.weight(1f))
                StatTile("Failures", w.failures.toString(), if (w.failures > 0) c.bad else c.ok, Modifier.weight(1f))
            }
            val flaky = w.flakiestLabel()
            val slower = w.slowerLabel()
            if (flaky != null || slower != null) {
                Spacer(Modifier.height(6.dp))
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    flaky?.let { StatTile("Flakiest", it, c.warn, Modifier.weight(1f)) }
                    slower?.let { StatTile("Slower", it, c.burn, Modifier.weight(1f)) }
                }
            }
        }

        // Day-grouped episodes
        history.days.forEach { day ->
            item(key = "day-${day.label}", contentType = "day") {
                SectionHead(day.label, "${day.episodes.size}")
            }
            items(day.episodes, key = { "${day.label}-${it.task}-${it.ended}-${it.runs.firstOrNull() ?: 0}" }, contentType = { "episode" }) { ep ->
                EpisodeCard(ep, actions)
            }
        }
        item { Spacer(Modifier.height(12.dp)) }
    }
}

@Composable
private fun StatTile(label: String, value: String, color: androidx.compose.ui.graphics.Color, modifier: Modifier = Modifier) {
    val c = LocalColors.current
    Column(
        modifier.clip(Shapes.r10).background(c.tile).padding(10.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        T(label.uppercase(), Type.tiny, c.dim, lines = 1)
        T(value, Type.title, color, bold = true, lines = 1)
    }
}

@Composable
private fun EpisodeCard(ep: Episode, actions: ViewerActions) {
    val c = LocalColors.current
    val lampColor = c.lamp(ep.lamp)
    val glyph = when (ep.lamp) {
        "Stop" -> "✕"
        "Missed" -> "▲"
        "Fix" -> "◐"
        "Caution" -> "!"
        "Go" -> "●"
        else -> "○"
    }
    CardBox(
        borderColor = if (ep.lamp == "Stop") c.bad.copy(alpha = 0.65f) else c.border,
        onClick = { actions.onOpenRunStrip(ep.task, ep.who) },
    ) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            T(glyph, Type.title, lampColor, bold = true)
            Column(Modifier.weight(1f)) {
                T("${ep.who} · ${ep.what}", Type.body, c.bright, bold = ep.lamp == "Stop", lines = 1)
                if (ep.sub.isNotBlank()) T(ep.sub, Type.tiny, c.dim, lines = 1)
            }
            T(ep.whenText, Type.tiny, c.dim)
        }
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            ep.marks.takeLast(16).forEach { m ->
                val mc = when (m) {
                    "stop" -> c.bad
                    "retry" -> c.warn
                    "missed" -> c.warn
                    "stopped" -> c.dim
                    else -> c.ok
                }
                Box(Modifier.width(5.dp).height(9.dp).clip(Shapes.r2).background(mc))
            }
            Spacer(Modifier.weight(1f))
            ep.chip?.takeIf { it.size >= 2 }?.let { ch ->
                val chColor = when (ch[1]) {
                    "bad" -> c.bad
                    "warn" -> c.warn
                    "ok" -> c.ok
                    else -> c.dim
                }
                Chip(ch[0], chColor)
            }
        }
    }
}
