package io.github.nathanielinman.switchyard.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.unit.dp
import io.github.nathanielinman.switchyard.LocalColors
import io.github.nathanielinman.switchyard.LogSheetState
import io.github.nathanielinman.switchyard.RunStripState
import io.github.nathanielinman.switchyard.TaskLine
import io.github.nathanielinman.switchyard.Type
import io.github.nathanielinman.switchyard.UiState
import io.github.nathanielinman.switchyard.ago
import io.github.nathanielinman.switchyard.approx
import io.github.nathanielinman.switchyard.duration
import io.github.nathanielinman.switchyard.humanBytes
import kotlin.math.max

@Composable
private fun SheetHeader(title: String, subtitle: String? = null, onClose: () -> Unit, trailing: @Composable (() -> Unit)? = null) {
    val c = LocalColors.current
    Row(
        Modifier.fillMaxWidth().background(c.well).padding(horizontal = 16.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            Modifier.clip(RoundedCornerShape(8.dp)).border(1.dp, c.border, RoundedCornerShape(8.dp))
                .clickable(onClick = onClose).padding(horizontal = 10.dp, vertical = 5.dp),
        ) { T("‹ Back", Type.small, c.fg) }
        Column(Modifier.weight(1f)) {
            T(title, Type.title, c.bright, bold = true, lines = 1)
            if (!subtitle.isNullOrBlank()) T(subtitle, Type.tiny, c.dim, lines = 1)
        }
        trailing?.invoke()
    }
}

@Composable
fun TaskSheet(task: TaskLine, now: Double, watching: Boolean, actions: ViewerActions) {
    val c = LocalColors.current
    BackHandler { actions.onOpenTask(null) }
    Column(Modifier.fillMaxSize().background(c.panel)) {
        SheetHeader(
            title = task.label,
            subtitle = task.id,
            onClose = { actions.onOpenTask(null) },
            trailing = if (task.active) {
                { WatchButton(watching, onClick = { actions.onToggleWatchJob(task.id, task.label) }) }
            } else null,
        )
        Column(
            Modifier.weight(1f).verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            CardBox {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Dot(c.lamp(if (task.unreachable != null) "grey" else if (task.overdue) "overdue" else task.phase), 8.dp)
                    T(task.statusLine, Type.body, c.bright, bold = true)
                }
                if (task.description.isNotBlank()) T(task.description, Type.small, c.fg)
                val meta = buildList {
                    task.machine?.let { add("machine: $it") }
                    task.place?.let { add("place: $it") }
                    task.typical?.let { add("typical: ~${approx(it)}") }
                    task.mem?.let { add("mem: ${humanBytes(it)}") }
                    task.nextLabel?.let { add("next: $it") }
                }
                if (meta.isNotEmpty()) T(meta.joinToString(" · "), Type.tiny, c.dim)
                if (task.tags.isNotEmpty()) {
                    Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        task.tags.forEach { Chip(it, c.accent) }
                    }
                }
            }

            task.target?.let { tg ->
                CardBox(borderColor = c.target(tg.state).copy(alpha = 0.6f)) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                        T("Target: ${tg.name}", Type.small, c.bright, bold = true)
                        Chip(tg.chip, c.target(tg.state))
                    }
                    T(tg.detail, Type.tiny, c.dim)
                }
            }

            task.errorText?.let { err ->
                CardBox(borderColor = c.bad.copy(alpha = 0.7f)) {
                    T("Last error", Type.tiny, c.bad, bold = true)
                    T(err, Type.small, c.bright)
                    task.errorLoc?.let { T(it, Type.tiny, c.dim) }
                }
            }

            task.last?.let { last ->
                CardBox {
                    T("Last run", Type.tiny, c.dim, bold = true)
                    T("${last.outcome} ${ago(now - last.at)} · ${duration(last.duration)}", Type.small, c.fg)
                    last.message?.let { T(it, Type.tiny, c.dim) }
                }
            }

            Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                Box(
                    Modifier.clip(RoundedCornerShape(10.dp)).background(c.accent)
                        .clickable { actions.onOpenLog(task.id, task.label) }
                        .padding(horizontal = 16.dp, vertical = 10.dp),
                ) { T("Open log", Type.small, c.well, bold = true) }
                Box(
                    Modifier.clip(RoundedCornerShape(10.dp)).border(1.dp, c.border, RoundedCornerShape(10.dp))
                        .clickable { actions.onOpenRunStrip(task.id, task.label) }
                        .padding(horizontal = 16.dp, vertical = 10.dp),
                ) { T("Run history", Type.small, c.bright) }
            }
        }
    }
}

@Composable
fun RunStripSheet(strip: RunStripState, now: Double, actions: ViewerActions) {
    val c = LocalColors.current
    var selected by remember(strip.taskId) { mutableStateOf(0) }
    BackHandler { actions.onCloseRunStrip() }
    Column(Modifier.fillMaxSize().background(c.panel)) {
        SheetHeader(title = strip.label, subtitle = "${strip.records.size} recent runs", onClose = actions::onCloseRunStrip)
        Column(
            Modifier.weight(1f).verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (strip.loading) {
                T("Loading runs…", Type.small, c.dim)
            } else if (strip.error != null) {
                T(strip.error, Type.small, c.bad)
            } else if (strip.records.isEmpty()) {
                T("No recorded runs yet.", Type.small, c.dim)
            } else {
                val maxDur = max(1.0, strip.records.maxOf { max(it.buildSecs, it.ended - it.started) })
                CardBox {
                    T("Duration strip (newest left)", Type.tiny, c.dim)
                    Row(
                        Modifier.fillMaxWidth().height(64.dp).horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(5.dp),
                        verticalAlignment = Alignment.Bottom,
                    ) {
                        strip.records.forEachIndexed { idx, rec ->
                            val dur = max(rec.buildSecs, rec.ended - rec.started)
                            val frac = (dur / maxDur).coerceIn(0.12, 1.0).toFloat()
                            val col = when (rec.outcome) {
                                "ok" -> c.ok
                                "failed" -> c.bad
                                "missed" -> c.warn
                                else -> c.dim
                            }
                            Box(
                                Modifier.width(if (idx == selected) 18.dp else 12.dp)
                                    .height((56 * frac).dp)
                                    .clip(RoundedCornerShape(3.dp))
                                    .background(col)
                                    .let { if (idx == selected) it.border(1.dp, c.bright, RoundedCornerShape(3.dp)) else it }
                                    .clickable { selected = idx },
                            )
                        }
                    }
                }

                val rec = strip.records.getOrNull(selected) ?: strip.records.first()
                CardBox(borderColor = if (rec.outcome == "failed") c.bad.copy(alpha = 0.65f) else c.border) {
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                        T("${rec.outcome} · ${duration(rec.ended - rec.started)}", Type.body, c.bright, bold = true)
                        T(ago(now - rec.ended), Type.tiny, c.dim)
                    }
                    val meta = buildList {
                        rec.place?.let { add("on $it") }
                        rec.git?.sha?.takeIf { it.isNotBlank() }?.let { add(it.take(7)) }
                        if (rec.queuedSecs >= 1.0) add("queued ${duration(rec.queuedSecs)}")
                        if (rec.peakMem != null) {
                            add("peak ${humanBytes(rec.peakMem)}" + (rec.memCap?.let { " / ${humanBytes(it)}" } ?: ""))
                        }
                    }
                    if (meta.isNotEmpty()) T(meta.joinToString(" · "), Type.tiny, c.dim)
                    rec.steps.forEach { st ->
                        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                            T(st.name + if (st.attempts > 1) " (x${st.attempts})" else "", Type.small, c.fg)
                            T(duration(st.secs), Type.small, c.dim)
                        }
                    }
                    rec.error?.let { e -> T(e.text, Type.tiny, c.bad) }
                    if (rec.failedTests.isNotEmpty()) {
                        T("Failed tests:", Type.tiny, c.bad, bold = true)
                        rec.failedTests.take(10).forEach { ft -> T("  • $ft", Type.tiny, c.fg) }
                    }
                    Box(
                        Modifier.padding(top = 4.dp).clip(RoundedCornerShape(8.dp)).background(c.accent)
                            .clickable { actions.onOpenLog(rec.task, strip.label, rec.run) }
                            .padding(horizontal = 14.dp, vertical = 8.dp),
                    ) { T("Open this run's log", Type.small, c.well, bold = true) }
                }
            }
        }
    }
}

@Composable
fun LogSheet(log: LogSheetState, watching: Boolean, actions: ViewerActions) {
    val c = LocalColors.current
    val clipboard = LocalClipboardManager.current
    val listState = rememberLazyListState()
    val lines = remember(log.lines, log.text) {
        if (log.lines.isNotEmpty()) log.lines
        else if (log.text.isEmpty()) emptyList()
        else log.text.trimEnd('\n').split('\n')
    }
    val errIdx = log.reply?.errorLine
    val errText = log.reply?.errorText

    LaunchedEffect(lines.size, errIdx, log.follow) {
        if (errIdx != null && errIdx in lines.indices && !log.follow) {
            listState.scrollToItem(max(0, errIdx - 3))
        } else if (log.follow && lines.isNotEmpty()) {
            listState.scrollToItem(lines.lastIndex)
        }
    }

    BackHandler { actions.onCloseLog() }
    Column(Modifier.fillMaxSize().background(c.panel)) {
        SheetHeader(
            title = log.title,
            subtitle = buildList {
                log.reply?.phase?.let(::add)
                log.run?.let { add("run $it") }
                if (lines.isNotEmpty()) add("${lines.size} lines")
                // What is there stays readable while it is asked for again.
                if (lines.isNotEmpty()) log.error?.let(::add)
            }.joinToString(" · "),
            onClose = actions::onCloseLog,
            trailing = if (log.run == null && log.reply?.active == true) {
                { WatchButton(watching, onClick = { actions.onToggleWatchJob(log.id, log.title) }) }
            } else null,
        )

        Row(
            Modifier.fillMaxWidth().background(c.tile).padding(horizontal = 16.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (log.run == null) {
                Chip(
                    text = if (log.follow) "Following" else "Follow",
                    color = if (log.follow) c.warn else c.dim,
                    filled = log.follow,
                    modifier = Modifier.clickable(onClick = actions::onToggleLogFollow),
                )
            }
            if (!errText.isNullOrBlank()) {
                Chip(
                    text = "Copy error",
                    color = c.bad,
                    modifier = Modifier.clickable { clipboard.setText(AnnotatedString(errText)) },
                )
            }
        }

        Box(Modifier.weight(1f).fillMaxWidth().background(c.well)) {
            when {
                log.loading -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                    T("Loading log…", Type.small, c.dim)
                }
                log.error != null && lines.isEmpty() -> Box(Modifier.fillMaxSize().padding(16.dp), contentAlignment = Alignment.Center) {
                    T(log.error, Type.small, c.bad)
                }
                lines.isEmpty() -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                    T("Log is empty.", Type.small, c.dim)
                }
                else -> LazyColumn(
                    state = listState,
                    modifier = Modifier.fillMaxSize().horizontalScroll(rememberScrollState()).padding(10.dp),
                ) {
                    itemsIndexed(lines, contentType = { _, _ -> "line" }) { idx, line ->
                        val isErr = idx == errIdx
                        val isStep = line.startsWith("=====")
                        val bg = if (isErr) c.bad.copy(alpha = 0.25f) else androidx.compose.ui.graphics.Color.Transparent
                        val fg = when {
                            isErr -> c.bad
                            isStep -> c.accent
                            else -> c.fg
                        }
                        Box(Modifier.background(bg).padding(horizontal = 4.dp, vertical = 1.dp)) {
                            T(line.ifEmpty { " " }, Type.code, fg, bold = isErr || isStep)
                        }
                    }
                }
            }
        }
    }
}

@Composable
fun PeersSheet(state: UiState, actions: ViewerActions) {
    val c = LocalColors.current
    var link by remember { mutableStateOf("") }
    var problem by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }

    BackHandler { actions.onShowPeers(false) }
    Column(Modifier.fillMaxSize().background(c.panel)) {
        SheetHeader(
            title = "Paired hubs",
            subtitle = "Automatic failover across awake fleet hubs",
            onClose = { actions.onShowPeers(false) },
        )
        Column(
            Modifier.weight(1f).verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            state.peers.forEach { ep ->
                val isActive = state.activePeer?.url == ep.url
                val isPinned = state.preferredUrl == ep.url
                CardBox(borderColor = if (isActive) c.ok.copy(alpha = 0.65f) else c.border) {
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Dot(if (isActive) c.ok else c.dim, 8.dp)
                        Column(Modifier.weight(1f)) {
                            T(ep.displayName, Type.body, c.bright, bold = true)
                            T(ep.url, Type.tiny, c.dim, lines = 1)
                        }
                        if (isActive) Chip("active", c.ok)
                        if (isPinned) Chip("primary", c.accent)
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Box(
                            Modifier.clip(RoundedCornerShape(7.dp)).border(1.dp, c.border, RoundedCornerShape(7.dp))
                                .clickable { actions.onPinPeer(if (isPinned) null else ep.url) }
                                .padding(horizontal = 10.dp, vertical = 5.dp),
                        ) { T(if (isPinned) "Unpin" else "Prefer", Type.tiny, c.accent) }
                        Box(
                            Modifier.clip(RoundedCornerShape(7.dp)).border(1.dp, c.bad.copy(alpha = 0.5f), RoundedCornerShape(7.dp))
                                .clickable { actions.onRemovePeer(ep.url) }
                                .padding(horizontal = 10.dp, vertical = 5.dp),
                        ) { T("Remove", Type.tiny, c.bad) }
                    }
                }
            }

            SectionHead("Add hub")
            CardBox {
                T("Paste a switchyard://pair link from another machine in your fleet.", Type.tiny, c.dim)
                Box(
                    Modifier.fillMaxWidth().clip(RoundedCornerShape(8.dp)).background(c.well)
                        .border(1.dp, c.border, RoundedCornerShape(8.dp)).padding(10.dp),
                ) {
                    if (link.isEmpty()) T("switchyard://pair?url=…&token=…", Type.small, c.dim)
                    BasicTextField(
                        value = link,
                        onValueChange = { link = it },
                        textStyle = Type.small.copy(color = c.bright),
                        cursorBrush = SolidColor(c.accent),
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
                problem?.let { T(it, Type.tiny, c.bad) }
                Box(
                    Modifier.clip(RoundedCornerShape(8.dp)).background(c.accent)
                        .clickable(enabled = !busy && link.isNotBlank()) {
                            busy = true
                            actions.onPairLink(link) { err ->
                                problem = err
                                busy = false
                                if (err == null) link = ""
                            }
                        }
                        .padding(horizontal = 14.dp, vertical = 8.dp),
                ) { T(if (busy) "Pairing…" else "Add hub", Type.small, c.well, bold = true) }
            }
        }
    }
}
