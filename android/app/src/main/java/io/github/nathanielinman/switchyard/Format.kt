package io.github.nathanielinman.switchyard

import kotlin.math.max
import kotlin.math.roundToLong

fun clock(secs: Double): String {
    val s = max(0.0, secs).toLong()
    val h = s / 3600
    val m = (s / 60) % 60
    val sec = s % 60
    return if (h > 0) "%d:%02d:%02d".format(h, m, sec) else "%d:%02d".format(m, sec)
}

fun approx(secs: Double): String {
    val s = max(0.0, secs).roundToLong()
    return when {
        s < 60 -> "${s}s"
        s < 3600 -> "${(s / 60.0).roundToLong()}m"
        else -> "%dh%02d".format(s / 3600, (s / 60) % 60)
    }
}

fun duration(secs: Double): String {
    val s = max(0.0, secs).roundToLong()
    return when {
        s < 60 -> "${s}s"
        s < 3600 -> "${s / 60}m ${s % 60}s"
        else -> "${s / 3600}h ${(s / 60) % 60}m"
    }
}

fun ago(secs: Double): String {
    val s = max(0.0, secs)
    return when {
        s < 45 -> "just now"
        s < 3600 -> "${max(1L, (s / 60.0).roundToLong())}m ago"
        s < 86400 -> "${(s / 3600.0).roundToLong()}h ago"
        s < 2 * 86400 -> "yesterday"
        else -> "${(s / 86400.0).toLong()}d ago"
    }
}

fun humanBytes(bytes: Long): String {
    if (bytes <= 0) return "0 B"
    val gb = 1_073_741_824.0
    val mb = 1_048_576.0
    val kb = 1024.0
    return when {
        bytes >= gb -> "%.1f GB".format(bytes / gb)
        bytes >= mb -> "%.0f MB".format(bytes / mb)
        bytes >= kb -> "%.0f KB".format(bytes / kb)
        else -> "$bytes B"
    }
}

fun shortTaskName(label: String, id: String): String {
    if (label.isNotBlank()) return label
    return id
}
