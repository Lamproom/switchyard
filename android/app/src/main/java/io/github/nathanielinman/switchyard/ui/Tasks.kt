package io.github.nathanielinman.switchyard.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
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
import androidx.compose.foundation.rememberScrollState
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
import io.github.nathanielinman.switchyard.LocalColors
import io.github.nathanielinman.switchyard.Screen
import io.github.nathanielinman.switchyard.Shapes
import io.github.nathanielinman.switchyard.TaskLine
import io.github.nathanielinman.switchyard.Type
import io.github.nathanielinman.switchyard.WatchedMeta

@Composable
fun TasksView(
    screen: Screen,
    watchedJobs: Map<String, WatchedMeta>,
    actions: ViewerActions,
) {
    val c = LocalColors.current
    var selectedChip by remember { mutableStateOf<String?>(null) }
    var query by remember { mutableStateOf("") }

    val taskChips = remember(screen.chips) { screen.chips.filter { it.kind != "monitors" } }
    val allCount = remember(screen.tasks) { screen.tasks.count { !it.shelf } }
    val allFailed = remember(screen.needs) { screen.needs.count { it.kind == "failed" } }
    val filtered = remember(screen.tasks, selectedChip, query) {
        val q = query.trim()
        screen.tasks.filter { t ->
            if (t.shelf && q.isEmpty()) return@filter false
            if (selectedChip != null && selectedChip !in t.chips) return@filter false
            if (q.isEmpty()) true else {
                t.label.contains(q, ignoreCase = true) ||
                    t.id.contains(q, ignoreCase = true) ||
                    t.description.contains(q, ignoreCase = true) ||
                    t.tags.any { it.contains(q, ignoreCase = true) }
            }
        }
    }

    Column(Modifier.fillMaxSize()) {
        // Chip bar
        Row(
            Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(horizontal = 16.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            FilterChip("All", allCount, allFailed, selectedChip == null, dim = false) {
                selectedChip = null
            }
            taskChips.forEach { chip ->
                FilterChip(
                    name = chip.name,
                    count = chip.count,
                    failed = chip.failed,
                    on = selectedChip == chip.name,
                    dim = chip.unreachable != null,
                ) {
                    selectedChip = if (selectedChip == chip.name) null else chip.name
                }
            }
        }

        // Filter field
        Box(
            Modifier.fillMaxWidth().padding(horizontal = 16.dp)
                .clip(Shapes.r10)
                .background(c.tile)
                .border(1.dp, if (query.isEmpty()) c.border else c.accent, Shapes.r10)
                .padding(horizontal = 12.dp, vertical = 9.dp),
        ) {
            if (query.isEmpty()) T("filter tasks…", Type.body, c.dim, lines = 1)
            BasicTextField(
                value = query,
                onValueChange = { query = it },
                singleLine = true,
                textStyle = Type.body.copy(color = c.bright),
                cursorBrush = SolidColor(c.accent),
                modifier = Modifier.fillMaxWidth(),
            )
        }

        LazyColumn(
            Modifier.weight(1f),
            contentPadding = PaddingValues(horizontal = 16.dp, vertical = 10.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            items(filtered, key = { it.id }, contentType = { "task" }) { task ->
                TaskCard(task, watchedJobs.containsKey(task.id), actions)
            }
            if (filtered.isEmpty()) {
                item {
                    Box(Modifier.fillMaxWidth().padding(vertical = 32.dp), contentAlignment = Alignment.Center) {
                        T("No matching tasks", Type.small, c.dim)
                    }
                }
            }
            item { Spacer(Modifier.height(10.dp)) }
        }
    }
}

@Composable
private fun FilterChip(
    name: String,
    count: Int,
    failed: Int,
    on: Boolean,
    dim: Boolean,
    onClick: () -> Unit,
) {
    val c = LocalColors.current
    val bg = if (on) c.accent else c.tile
    val fg = if (on) c.well else if (dim) c.dim else c.fg
    Row(
        Modifier.clip(Shapes.r14)
            .background(bg)
            .border(1.dp, if (on) c.accent else c.border, Shapes.r14)
            .clickable(onClick = onClick)
            .padding(horizontal = 10.dp, vertical = 5.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        T(name, Type.tiny, fg, bold = on, lines = 1)
        if (count > 0) T(count.toString(), Type.tiny, if (on) c.well else c.dim)
        if (failed > 0) T("!", Type.tiny, if (on) c.well else c.bad, bold = true)
    }
}

@Composable
private fun TaskCard(task: TaskLine, watching: Boolean, actions: ViewerActions) {
    val c = LocalColors.current
    val lampState = when {
        task.unreachable != null -> "grey"
        task.phase == "failed" -> "failed"
        task.overdue -> "overdue"
        else -> task.phase
    }
    val border = when {
        task.unreachable != null -> c.border
        task.phase == "failed" -> c.bad.copy(alpha = 0.7f)
        task.active -> c.warn.copy(alpha = 0.6f)
        task.target?.state == "failed" -> c.bad.copy(alpha = 0.45f)
        task.target?.state == "behind" -> c.warn.copy(alpha = 0.45f)
        else -> c.border
    }

    CardBox(borderColor = border, onClick = { actions.onOpenTask(task.id) }) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Dot(c.lamp(lampState), 8.dp)
            Column(Modifier.weight(1f)) {
                T(task.label, Type.body, if (task.unreachable != null) c.dim else c.bright, bold = true, lines = 1)
                if (task.subtitle.isNotBlank()) T(task.subtitle, Type.tiny, c.dim, lines = 1)
            }
            if (task.watched) Chip("systemd", c.dim)
            task.target?.let { tg -> Chip(tg.chip, c.target(tg.state)) }
        }
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.SpaceBetween) {
            T(task.statusLine, Type.small, if (task.phase == "failed") c.bad else if (task.overdue) c.violet else c.dim, lines = 1, modifier = Modifier.weight(1f))
            if (task.active) {
                WatchButton(watching, onClick = { actions.onToggleWatchJob(task.id, task.label) })
            }
        }
        task.errorText?.takeIf { task.phase == "failed" }?.let { err ->
            T(err, Type.tiny, c.bad, lines = 1)
        }
    }
}
