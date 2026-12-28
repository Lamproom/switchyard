package io.github.nathanielinman.switchyard

import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

/** Parses `#rrggbbaa` or `#rrggbb` into a Compose [Color]. */
fun hex(s: String?, fallback: Color = Color.Magenta): Color {
    val h = s?.removePrefix("#") ?: return fallback
    val v = h.toLongOrNull(16) ?: return fallback
    return when (h.length) {
        8 -> Color(((v and 0xff) shl 24) or (v shr 8))
        6 -> Color(0xff000000 or v)
        else -> fallback
    }
}

/**
 * Shared Nord palette delivered by `yard serve` from `bar-anchor`.
 * Color has fixed meaning: ok (green) idle/passed, warn (amber) building/queued,
 * bad (red) failed/down, violet missed/overdue, dim unreachable/stopped.
 */
@Immutable
data class Colors(
    val panel: Color,
    val well: Color,
    val tile: Color,
    val tileHover: Color,
    val border: Color,
    val fg: Color,
    val bright: Color,
    val dim: Color,
    val accent: Color,
    val ok: Color,
    val warn: Color,
    val burn: Color,
    val bad: Color,
    val violet: Color,
    val frost: Color,
    val blue: Color,
) {
    fun lamp(state: String): Color = when (state) {
        "failed", "red", "down", "Stop" -> bad
        "building", "queued", "waiting", "busy", "amber", "Caution", "held" -> warn
        "overdue", "Missed" -> violet
        "ok", "running", "green", "up", "Go" -> ok
        "Fix" -> burn
        else -> dim
    }

    fun target(state: String): Color = when (state) {
        "failed" -> bad
        "behind", "head+dirty" -> warn
        "head" -> ok
        else -> dim
    }

    companion object {
        fun from(p: WirePalette) = Colors(
            panel = hex(p.panel),
            well = hex(p.well),
            tile = hex(p.tile),
            tileHover = hex(p.tileHover),
            border = hex(p.border),
            fg = hex(p.fg),
            bright = hex(p.bright),
            dim = hex(p.dim),
            accent = hex(p.accent),
            ok = hex(p.ok),
            warn = hex(p.warn),
            burn = hex(p.burn),
            bad = hex(p.bad),
            violet = hex(p.violet),
            frost = hex(p.frost),
            blue = hex(p.blue),
        )

        val default = Colors(
            panel = Color(0xff1e2024),
            well = Color(0xff17191c),
            tile = Color(0xff26292e),
            tileHover = Color(0xff2f3339),
            border = Color(0xff363b43),
            fg = Color(0xffc5c8c6),
            bright = Color(0xffeceff4),
            dim = Color(0xff7c838e),
            accent = Color(0xff88c0d0),
            ok = Color(0xffa3be8c),
            warn = Color(0xffebcb8b),
            burn = Color(0xffd08770),
            bad = Color(0xffbf616a),
            violet = Color(0xffb48ead),
            frost = Color(0xff8fbcbb),
            blue = Color(0xff81a1c1),
        )
    }
}

val Mono = FontFamily(
    Font(R.font.jetbrains_mono_regular, FontWeight.Normal),
    Font(R.font.jetbrains_mono_bold, FontWeight.Bold),
)

val LocalColors = staticCompositionLocalOf { Colors.default }

object Shapes {
    val r2 = RoundedCornerShape(2.dp)
    val r3 = RoundedCornerShape(3.dp)
    val r4 = RoundedCornerShape(4.dp)
    val r6 = RoundedCornerShape(6.dp)
    val r7 = RoundedCornerShape(7.dp)
    val r8 = RoundedCornerShape(8.dp)
    val r10 = RoundedCornerShape(10.dp)
    val r12 = RoundedCornerShape(12.dp)
    val r14 = RoundedCornerShape(14.dp)
}

object Type {
    val body = TextStyle(fontFamily = Mono, fontSize = 13.sp, lineHeight = 18.sp)
    val bodyBold = body.copy(fontWeight = FontWeight.Bold)
    val small = TextStyle(fontFamily = Mono, fontSize = 11.sp, lineHeight = 15.sp)
    val smallBold = small.copy(fontWeight = FontWeight.Bold)
    val tiny = TextStyle(fontFamily = Mono, fontSize = 10.sp, lineHeight = 13.sp, letterSpacing = 0.6.sp)
    val tinyBold = tiny.copy(fontWeight = FontWeight.Bold)
    val sectionLabel = tiny.copy(letterSpacing = 1.2.sp, fontWeight = FontWeight.Bold)
    val title = TextStyle(fontFamily = Mono, fontSize = 14.sp, lineHeight = 19.sp)
    val titleBold = title.copy(fontWeight = FontWeight.Bold)
    val headline = TextStyle(fontFamily = Mono, fontSize = 19.sp, lineHeight = 25.sp, fontWeight = FontWeight.Bold)
    val big = TextStyle(fontFamily = Mono, fontSize = 24.sp, lineHeight = 28.sp, fontWeight = FontWeight.Bold)
    val code = TextStyle(fontFamily = Mono, fontSize = 11.sp, lineHeight = 15.sp)
    val codeBold = code.copy(fontWeight = FontWeight.Bold)
}

@Composable
fun SwitchyardTheme(colors: Colors, content: @Composable () -> Unit) {
    CompositionLocalProvider(LocalColors provides colors, content = content)
}
