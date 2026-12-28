package io.github.nathanielinman.switchyard

import kotlin.math.max
import kotlin.math.roundToLong

fun clock(secs: Double): String {
    val s = max(0.0, secs).toLong()
    val h = s / 3600
    val m = (s / 60) % 60
    val sec = s % 60
    return buildString(8) {
        if (h > 0) {
            append(h).append(':')
            if (m < 10) append('0')
        }
        append(m).append(':')
        if (sec < 10) append('0')
        append(sec)
    }
}

fun approx(secs: Double): String {
    val s = max(0.0, secs).roundToLong()
    return when {
        s < 60 -> "${s}s"
        s < 3600 -> "${(s / 60.0).roundToLong()}m"
        else -> {
            val h = s / 3600
            val m = (s / 60) % 60
            if (m < 10) "${h}h0${m}" else "${h}h${m}"
        }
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
    val gb = 1_073_741_824L
    val mb = 1_048_576L
    val kb = 1024L
    return when {
        bytes >= gb -> {
            val tenths = ((bytes.toDouble() / gb) * 10.0).roundToLong()
            "${tenths / 10}.${tenths % 10} GB"
        }
        bytes >= mb -> "${(bytes.toDouble() / mb).roundToLong()} MB"
        bytes >= kb -> "${(bytes.toDouble() / kb).roundToLong()} KB"
        else -> "$bytes B"
    }
}

fun shortTaskName(label: String, id: String): String {
    if (label.isNotBlank()) return label
    return id
}
