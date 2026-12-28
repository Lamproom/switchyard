package io.github.nathanielinman.switchyard.ui

import androidx.compose.foundation.Canvas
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
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import io.github.nathanielinman.switchyard.CarLine
import io.github.nathanielinman.switchyard.DepotLine
import io.github.nathanielinman.switchyard.LocalColors
import io.github.nathanielinman.switchyard.NeedLine
import io.github.nathanielinman.switchyard.Screen
import io.github.nathanielinman.switchyard.Shapes
import io.github.nathanielinman.switchyard.Type
import io.github.nathanielinman.switchyard.WatchedMeta
import io.github.nathanielinman.switchyard.approx
import io.github.nathanielinman.switchyard.clock
import io.github.nathanielinman.switchyard.humanBytes
import kotlinx.coroutines.flow.StateFlow
import kotlin.math.max
import kotlin.math.roundToLong

private val DASH_STROKE = Stroke(width = 2f, pathEffect = PathEffect.dashPathEffect(floatArrayOf(6f, 4f)))

private fun fmtTenths(v: Double): String {
    val t = (v * 10.0).roundToLong()
    val sign = if (t < 0) "-" else ""
    val abs = kotlin.math.abs(t)
    return "$sign${abs / 10}.${abs % 10}"
}

@Composable
private fun ElapsedText(
    since: Double,
    baseNow: Double,
    clockNow: StateFlow<Double>?,
    style: TextStyle,
    color: Color,
    bold: Boolean,
) {
    val now = if (clockNow != null) {
        val v by clockNow.collectAsStateWithLifecycle()
        if (v > 0.0) v else baseNow
    } else {
        baseNow
    }
    T(clock(now - since), style, color, bold = bold)
}

@Composable
fun LiveView(
    screen: Screen,
    watchedJobs: Map<String, WatchedMeta>,
    watchLine: Boolean,
    actions: ViewerActions,
    clockNow: StateFlow<Double>? = null,
) {
    val c = LocalColors.current
    LazyColumn(
        Modifier.fillMaxSize(),
        contentPadding = PaddingValues(horizontal = 16.dp, vertical = 10.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        // Main line header + Watch line toggle
        item {
            val h = screen.headline
            val border = if (h.waitingMemory) c.bad else if (h.active > 0) c.warn.copy(alpha = 0.55f) else c.border
            CardBox(borderColor = border) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceBetween) {
                    Column(Modifier.weight(1f)) {
                        T(
                            if (h.active > 0 || h.queued > 0) "Main line active" else "Main line idle",
                            Type.title,
                            c.bright,
                            bold = true,
                        )
                        val lineText = if (h.active > 0 || h.queued > 0) {
                            h.summary.ifBlank { "${h.active} running" }
                        } else {
                            h.idleSummary.ifBlank { "No jobs on the line" }
                        }
                        T(lineText, Type.small, c.dim, lines = 2)
                    }
                    WatchButton(watchLine, onClick = actions::onToggleWatchLine, label = if (watchLine) "Line" else "Watch line")
                }
                if (h.memTotal > 0 || h.memUsed != null) {
                    val memSummary = buildList {
                        h.memUsed?.let { used ->
                            add("builds ${humanBytes(used)}" + if (h.memCap > 0) " / ${humanBytes(h.memCap)}" else "")
                        }
                        if (h.memTotal > 0) {
                            add("free ${humanBytes(h.memAvailable)} / ${humanBytes(h.memTotal)}")
                        }
                    }.joinToString(" · ")
                    T(memSummary, Type.tiny, if (h.waitingMemory) c.bad else c.dim)
                }
                if (screen.notices.isNotEmpty()) {
                    screen.notices.forEach { n ->
                        T("! $n", Type.tiny, c.bad)
                    }
                }
            }
        }

        // Depots (when places are configured) or simple cars
        if (screen.depots.isNotEmpty()) {
            item(contentType = "section") { SectionHead("Places & lanes", "${screen.depots.size} active") }
            items(screen.depots, key = { "depot-${it.name}" }, contentType = { "depot" }) { depot ->
                DepotCard(depot, screen.now, watchedJobs, actions, clockNow)
            }
        } else if (screen.cars.isNotEmpty()) {
            item(contentType = "section") { SectionHead("Main line queue", "${screen.cars.size} jobs") }
            items(screen.cars, key = { "car-${it.id}" }, contentType = { "car" }) { car ->
                CarCard(car, screen.now, watchedJobs.containsKey(car.id), actions, clockNow)
            }
        }

        // Stranded jobs waiting for down places
        if (screen.stranded.isNotEmpty()) {
            item(contentType = "section") { SectionHead("Waiting for a place", "${screen.stranded.size}", c.bad) }
            items(screen.stranded, key = { "strand-${it.id}" }, contentType = { "stranded" }) { st ->
                CardBox(borderColor = c.bad.copy(alpha = 0.7f), onClick = { actions.onOpenLog(st.id, st.what) }) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                        T(st.what, Type.body, c.bright, bold = true, modifier = Modifier.weight(1f), lines = 1)
                        T(clock(st.waited), Type.small, c.bad)
                    }
                    T(listOf(st.from, st.why).filter { it.isNotBlank() }.joinToString(" · "), Type.tiny, c.dim)
                }
            }
        }

        // 1-hour + projected timeline tracks
        if (screen.tracks.isNotEmpty()) {
            item {
                SectionHead("Timeline")
                T(screen.headline.stats, Type.tiny, c.dim, Modifier.padding(bottom = 2.dp), lines = 1)
                TimelineCard(screen)
            }
        }

        // Needs you
        if (screen.needs.isNotEmpty()) {
            item(contentType = "section") { SectionHead("Needs you", "${screen.needs.size}", c.bad) }
            items(screen.needs, key = { "need-${it.id}-${it.kind}" }, contentType = { "need" }) { need ->
                NeedCard(need, actions)
            }
        }

        // Coming up
        if (screen.coming.isNotEmpty()) {
            item { SectionHead("Coming up", "next ${screen.coming.size}") }
            item {
                CardBox {
                    screen.coming.forEachIndexed { idx, item ->
                        Row(
                            Modifier.fillMaxWidth()
                                .clickable { actions.onOpenTask(item.id) }
                                .padding(vertical = 3.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween,
                        ) {
                            T(item.label, Type.body, c.bright, modifier = Modifier.weight(1f), lines = 1)
                            T(item.nextLabel, Type.small, c.accent)
                        }
                        if (idx < screen.coming.lastIndex) {
                            Box(Modifier.fillMaxWidth().height(1.dp).background(c.border.copy(alpha = 0.5f)))
                        }
                    }
                }
            }
        }

        item { Spacer(Modifier.height(12.dp)) }
    }
}

@Composable
private fun DepotCard(
    depot: DepotLine,
    now: Double,
    watchedJobs: Map<String, WatchedMeta>,
    actions: ViewerActions,
    clockNow: StateFlow<Double>?,
) {
    val c = LocalColors.current
    val lampColor = c.lamp(depot.lamp)
    val border = when {
        depot.down != null -> c.bad
        depot.lamp == "busy" -> c.warn.copy(alpha = 0.5f)
        else -> c.border
    }
    CardBox(borderColor = border) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Dot(lampColor, 8.dp)
            T(depot.name, Type.title, c.bright, bold = true)
            if (depot.word != null) {
                Chip(depot.word, if (depot.down != null) c.bad else c.warn)
            }
            Spacer(Modifier.weight(1f))
            val capText = buildList {
                val running = depot.jobs.count { !it.waiting }
                if (depot.maxJobs > 0) add("$running/${depot.maxJobs} jobs")
                if (depot.cores != null && depot.cores > 0) add("${fmtTenths(depot.coresUsed)}/${depot.cores.roundToLong()}c")
            }.joinToString(" · ")
            if (capText.isNotBlank()) T(capText, Type.tiny, c.dim)
        }

        if (depot.down != null) {
            T(depot.down.reason.ifBlank { "unreachable" }, Type.small, c.bad)
            T(depot.down.whenText.replace("\n", " · "), Type.tiny, c.dim)
        } else if (depot.jobs.isNotEmpty()) {
            ProgressBar(depot.load.toFloat(), if (depot.full) c.bad else c.warn, height = 3.dp)
            depot.jobs.forEach { job ->
                val watching = watchedJobs.containsKey(job.id)
                Column(
                    Modifier.fillMaxWidth()
                        .clip(Shapes.r8)
                        .background(c.well)
                        .clickable { actions.onOpenLog(job.id, job.what) }
                        .padding(horizontal = 10.dp, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Column(Modifier.weight(1f)) {
                            T(job.what, Type.body, c.bright, bold = !job.waiting, lines = 1)
                            val sub = buildList {
                                if (job.from.isNotBlank()) add(job.from)
                                job.step?.let(::add)
                            }.joinToString(" · ")
                            if (sub.isNotBlank()) T(sub, Type.tiny, if (job.long) c.bad else c.dim, lines = 1)
                        }
                        if (!job.waiting && job.since != null) {
                            ElapsedText(job.since, now, clockNow, Type.small, c.warn, bold = true)
                        } else {
                            T(job.right, Type.small, if (job.waiting) c.dim else c.warn, bold = !job.waiting)
                        }
                    }
                    if (!job.waiting) {
                        job.progress?.let { p -> ProgressBar(p.toFloat(), c.warn, height = 3.dp) }
                    }
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceBetween) {
                        val metrics = buildList {
                            if (job.usual != null && !job.waiting) add("~${approx(job.usual)}")
                            if (job.memUsed != null && job.memCap != null && job.memCap > 0) {
                                add("${humanBytes(job.memUsed)} / ${humanBytes(job.memCap)}")
                            } else if (job.memUsed != null) {
                                add(humanBytes(job.memUsed))
                            }
                            if (job.cores != null && job.cores > 0.05) add("${fmtTenths(job.cores)}c")
                        }.joinToString(" · ")
                        T(metrics.ifBlank { "tap for log" }, Type.tiny, c.dim, lines = 1)
                        WatchButton(watching, onClick = { actions.onToggleWatchJob(job.id, job.what) })
                    }
                }
            }
            if (depot.more > 0) {
                T("+${depot.more} more waiting", Type.tiny, c.dim)
            }
        } else {
            T("idle", Type.tiny, c.dim)
        }

        if (depot.ticks.isNotEmpty() || depot.foot.isNotBlank()) {
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                depot.ticks.forEach { t ->
                    Box(
                        Modifier.width(5.dp).height(10.dp).clip(Shapes.r2)
                            .background(if (t == "ok") c.ok else if (t == "failed") c.bad else c.dim),
                    )
                }
                Spacer(Modifier.weight(1f))
                if (depot.foot.isNotBlank()) {
                    T(depot.foot, Type.tiny, if (depot.footBad) c.bad else c.dim)
                }
            }
        }
    }
}

@Composable
private fun CarCard(
    car: CarLine,
    now: Double,
    watching: Boolean,
    actions: ViewerActions,
    clockNow: StateFlow<Double>?,
) {
    val c = LocalColors.current
    CardBox(
        borderColor = if (car.longWait) c.bad else if (car.running != null) c.warn.copy(alpha = 0.5f) else c.border,
        onClick = { actions.onOpenLog(car.id, car.what) },
    ) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceBetween) {
            Column(Modifier.weight(1f)) {
                T(car.what, Type.body, c.bright, bold = true, lines = 1)
                if (car.subtitle.isNotBlank()) T(car.subtitle, Type.tiny, c.dim, lines = 1)
            }
            if (car.running != null && car.since != null) {
                ElapsedText(car.since, now, clockNow, Type.small, if (car.longWait) c.bad else c.warn, bold = true)
            } else {
                T(car.left, Type.small, if (car.longWait) c.bad else c.warn, bold = car.running != null)
            }
        }
        car.progress?.let { ProgressBar(it.toFloat(), c.warn, height = 3.dp) }
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceBetween) {
            T(listOf(car.right, car.memUsed?.let(::humanBytes).orEmpty()).filter { it.isNotBlank() }.joinToString(" · "), Type.tiny, c.dim)
            WatchButton(watching, onClick = { actions.onToggleWatchJob(car.id, car.what) })
        }
    }
}

@Composable
private fun TimelineCard(screen: Screen) {
    val c = LocalColors.current
    val spanA = screen.span.getOrElse(0) { -3600.0 }
    val spanB = screen.span.getOrElse(1) { 300.0 }
    val total = max(1.0, spanB - spanA)

    CardBox {
        screen.tracks.forEach { tr ->
            val trackHeight = (tr.lines.coerceAtLeast(1) * 14 + 8).dp
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Column(Modifier.width(72.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                        Dot(c.lamp(tr.lamp), 6.dp)
                        T(tr.name, Type.tiny, c.bright, bold = true, lines = 1)
                    }
                    tr.word?.let { w -> T(w, Type.tiny, if (tr.wordBad) c.bad else c.dim, lines = 1) }
                }
                Canvas(
                    Modifier.weight(1f).height(trackHeight)
                        .clip(Shapes.r4)
                        .background(c.well),
                ) {
                    val w = size.width
                    val h = size.height
                    fun xOf(t: Double): Float = (((t - spanA) / total) * w).toFloat().coerceIn(0f, w)
                    val lineH = (h - 6f) / tr.lines.coerceAtLeast(1)

                    // Down stretches
                    tr.downs.forEach { pair ->
                        if (pair.size >= 2) {
                            val x1 = xOf(pair[0])
                            val x2 = max(x1 + 2f, xOf(pair[1]))
                            drawRect(c.bad.copy(alpha = 0.25f), Offset(x1, 0f), Size(x2 - x1, h))
                        }
                    }

                    // Bars
                    tr.bars.forEach { bar ->
                        val y = 3f + bar.line * lineH + 1f
                        val bh = (lineH - 2f).coerceAtLeast(6f)
                        val x1 = xOf(bar.start)
                        val x2 = max(x1 + 3f, xOf(bar.end))
                        when (bar.kind) {
                            "ok" -> drawRoundRect(c.ok, Offset(x1, y), Size(x2 - x1, bh), CornerRadius(3f, 3f))
                            "failed" -> drawRoundRect(c.bad, Offset(x1, y), Size(x2 - x1, bh), CornerRadius(3f, 3f))
                            "stopped" -> drawRoundRect(c.dim, Offset(x1, y), Size(x2 - x1, bh), CornerRadius(3f, 3f))
                            "running" -> {
                                val xNow = xOf(0.0).coerceIn(x1, x2)
                                if (xNow > x1) {
                                    drawRoundRect(c.warn, Offset(x1, y), Size(xNow - x1, bh), CornerRadius(3f, 3f))
                                }
                                if (x2 > xNow) {
                                    drawRoundRect(
                                        c.warn.copy(alpha = 0.65f),
                                        Offset(xNow, y),
                                        Size(x2 - xNow, bh),
                                        CornerRadius(3f, 3f),
                                        style = DASH_STROKE,
                                    )
                                }
                            }
                            else -> drawRoundRect(
                                c.accent.copy(alpha = 0.7f),
                                Offset(x1, y),
                                Size(x2 - x1, bh),
                                CornerRadius(3f, 3f),
                                style = DASH_STROKE,
                            )
                        }
                    }

                    // Now marker
                    val xNow = xOf(0.0)
                    drawLine(c.bright.copy(alpha = 0.8f), Offset(xNow, 0f), Offset(xNow, h), strokeWidth = 2f)
                }
            }
        }
        // Time ticks
        Row(Modifier.fillMaxWidth().padding(start = 80.dp), horizontalArrangement = Arrangement.SpaceBetween) {
            screen.ticks.take(5).forEach { tk ->
                T(tk.label, Type.tiny, if (tk.label == "now") c.bright else c.dim)
            }
        }
    }
}

@Composable
private fun NeedCard(need: NeedLine, actions: ViewerActions) {
    val c = LocalColors.current
    val col = when (need.kind) {
        "failed" -> c.bad
        "missed" -> c.violet
        else -> c.warn
    }
    CardBox(
        borderColor = col.copy(alpha = 0.65f),
        onClick = { actions.onOpenLog(need.id, need.label) },
    ) {
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            T(need.mark, Type.title, col, bold = true)
            Column(Modifier.weight(1f)) {
                T(need.label, Type.body, c.bright, bold = true, lines = 1)
                T(need.why, Type.tiny, c.dim, lines = 2)
            }
            T("log ›", Type.tiny, col)
        }
    }
}
