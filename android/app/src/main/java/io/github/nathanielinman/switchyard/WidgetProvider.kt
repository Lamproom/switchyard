package io.github.nathanielinman.switchyard

import android.app.PendingIntent
import android.appwidget.AppWidgetManager
import android.appwidget.AppWidgetProvider
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.text.format.DateFormat
import android.view.View
import android.widget.RemoteViews
import java.util.Date

/** Home screen widget fed by the latest cached [Glance]. */
class WidgetProvider : AppWidgetProvider() {
    override fun onUpdate(ctx: Context, manager: AppWidgetManager, ids: IntArray) {
        val rv = views(ctx)
        ids.forEach { manager.updateAppWidget(it, rv) }
        Watch.now(ctx)
    }

    companion object {
        private val ROWS = listOf(R.id.row1, R.id.row2, R.id.row3)

        fun update(ctx: Context) {
            val manager = AppWidgetManager.getInstance(ctx)
            val ids = manager.getAppWidgetIds(ComponentName(ctx, WidgetProvider::class.java))
            if (ids.isNotEmpty()) {
                val rv = views(ctx)
                ids.forEach { manager.updateAppWidget(it, rv) }
            }
        }

        private fun views(ctx: Context): RemoteViews {
            val v = RemoteViews(ctx.packageName, R.layout.widget)
            val open = PendingIntent.getActivity(
                ctx,
                0,
                Intent(ctx, MainActivity::class.java).setFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
                PendingIntent.FLAG_IMMUTABLE,
            )
            v.setOnClickPendingIntent(R.id.widget, open)
            val g = Store.glance(ctx)
            if (g == null) {
                v.setTextViewText(R.id.count, "")
                v.setTextViewText(R.id.machine, "")
                v.setTextViewText(
                    R.id.headline,
                    if (Store.peers(ctx).isEmpty()) "Open Switchyard to pair a hub." else "Waiting for fleet…",
                )
                ROWS.forEach { v.setViewVisibility(it, View.GONE) }
                v.setTextViewText(R.id.footer, "")
                return v
            }
            val color = when (g.lamp.state) {
                "failed" -> 0xffbf616a
                "building", "queued", "overdue" -> 0xffebcb8b
                "offline" -> 0xff7c838e
                else -> 0xffa3be8c
            }.toInt()
            v.setTextColor(R.id.lamp, color)
            v.setTextViewText(R.id.machine, g.machine)
            val count = g.activeCount + g.needs.count { it.kind == "failed" } + g.probesDown.size
            v.setTextViewText(R.id.count, if (g.away) "?" else if (count > 0) count.toString() else "✓")
            v.setTextColor(R.id.count, color)
            v.setTextViewText(
                R.id.headline,
                g.summary.ifBlank { if (g.needs.isEmpty()) "All quiet" else "${g.needs.size} need attention" },
            )
            val rows = g.active.map { j ->
                val place = j.place?.let { " [$it]" } ?: ""
                "● ${j.label}$place"
            } + g.needs.map { "${it.mark} ${it.label}" } + g.probesDown.map { "✕ ${it.machine}: ${it.label}" }
            ROWS.forEachIndexed { i, id ->
                val text = rows.getOrNull(i)
                v.setViewVisibility(id, if (text == null) View.GONE else View.VISIBLE)
                v.setTextViewText(id, text.orEmpty())
            }
            // Refreshed every 15 minutes at best, and not at all without a network.
            val asOf = DateFormat.getTimeFormat(ctx).format(Date((g.now * 1000.0).toLong()))
            val footer = buildList {
                add("as of $asOf")
                if (g.queuedCount > 0) add("${g.queuedCount} queued")
                if (g.clearsIn > 0) add("clears ~${approx(g.clearsIn)}")
                if (g.peersDown.isNotEmpty()) add("${g.peersDown.size} offline")
            }.joinToString(" · ")
            v.setTextViewText(R.id.footer, footer)
            return v
        }
    }
}
