package io.github.nathanielinman.switchyard.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.nathanielinman.switchyard.LocalColors
import io.github.nathanielinman.switchyard.Type

@Composable
fun T(
    text: String,
    style: TextStyle = Type.body,
    color: Color = LocalColors.current.fg,
    modifier: Modifier = Modifier,
    bold: Boolean = false,
    lines: Int = Int.MAX_VALUE,
) {
    Text(
        text = text,
        style = if (bold) style.copy(fontWeight = FontWeight.Bold) else style,
        color = color,
        maxLines = lines,
        overflow = TextOverflow.Ellipsis,
        modifier = modifier,
    )
}

@Composable
fun Dot(color: Color, size: Dp = 8.dp, modifier: Modifier = Modifier) {
    Box(modifier.size(size).clip(CircleShape).background(color))
}

@Composable
fun SignalLamp(state: String) {
    val c = LocalColors.current
    val redOn = state == "failed" || state == "red"
    val amberOn = state == "building" || state == "queued" || state == "waiting" || state == "amber"
    val greenOn = state == "ok" || state == "running" || state == "green" || state == "idle"
    Row(
        Modifier.clip(RoundedCornerShape(8.dp)).background(c.well)
            .border(1.dp, c.border, RoundedCornerShape(8.dp))
            .padding(horizontal = 5.dp, vertical = 4.dp),
        horizontalArrangement = Arrangement.spacedBy(3.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Dot(if (redOn) c.bad else c.border, 6.dp)
        Dot(if (amberOn) c.warn else c.border, 6.dp)
        Dot(if (greenOn) c.ok else c.border, 6.dp)
    }
}

@Composable
fun Chip(
    text: String,
    color: Color,
    filled: Boolean = false,
    modifier: Modifier = Modifier,
) {
    val c = LocalColors.current
    val bg = if (filled) color else color.copy(alpha = 0.14f)
    val fg = if (filled) c.well else color
    Box(
        modifier.clip(RoundedCornerShape(6.dp))
            .background(bg)
            .border(1.dp, color.copy(alpha = if (filled) 1f else 0.35f), RoundedCornerShape(6.dp))
            .padding(horizontal = 6.dp, vertical = 2.dp),
    ) {
        T(text, Type.tiny, fg, bold = filled, lines = 1)
    }
}

@Composable
fun CardBox(
    modifier: Modifier = Modifier,
    borderColor: Color = LocalColors.current.border,
    onClick: (() -> Unit)? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    val c = LocalColors.current
    val m = modifier.fillMaxWidth()
        .clip(RoundedCornerShape(12.dp))
        .background(c.tile)
        .border(1.dp, borderColor, RoundedCornerShape(12.dp))
        .let { if (onClick != null) it.clickable(onClick = onClick) else it }
        .padding(12.dp)
    Column(m, verticalArrangement = Arrangement.spacedBy(6.dp), content = content)
}

@Composable
fun SectionHead(
    title: String,
    trailing: String? = null,
    trailingColor: Color = LocalColors.current.dim,
    modifier: Modifier = Modifier,
) {
    val c = LocalColors.current
    Row(
        modifier.fillMaxWidth().padding(top = 6.dp, bottom = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        T(title.uppercase(), Type.tiny.copy(letterSpacing = 1.2.sp), c.dim, bold = true, lines = 1)
        androidx.compose.foundation.layout.Spacer(Modifier.weight(1f))
        if (!trailing.isNullOrBlank()) {
            T(trailing, Type.tiny, trailingColor, lines = 1)
        }
    }
}

@Composable
fun ProgressBar(fraction: Float, color: Color, modifier: Modifier = Modifier, height: Dp = 4.dp) {
    val c = LocalColors.current
    Box(modifier.fillMaxWidth().height(height).clip(RoundedCornerShape(3.dp)).background(c.well)) {
        Box(
            Modifier.fillMaxWidth(fraction.coerceIn(0f, 1f))
                .height(height)
                .clip(RoundedCornerShape(3.dp))
                .background(color),
        )
    }
}

@Composable
fun WatchButton(watching: Boolean, onClick: () -> Unit, label: String = if (watching) "Watching" else "Watch") {
    val c = LocalColors.current
    val col = if (watching) c.warn else c.dim
    Box(
        Modifier.clip(RoundedCornerShape(7.dp))
            .background(if (watching) c.warn.copy(alpha = 0.16f) else c.well)
            .border(1.dp, if (watching) c.warn else c.border, RoundedCornerShape(7.dp))
            .clickable(onClick = onClick)
            .padding(horizontal = 8.dp, vertical = 4.dp),
    ) {
        T(if (watching) "◉ $label" else "○ $label", Type.tiny, col, bold = watching, lines = 1)
    }
}
