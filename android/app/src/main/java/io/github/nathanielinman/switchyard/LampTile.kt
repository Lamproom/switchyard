package io.github.nathanielinman.switchyard

import android.annotation.SuppressLint
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/** Quick Settings tile showing active builds or failures from the cached [Glance]. */
class LampTile : TileService() {
    override fun onStartListening() {
        val tile = qsTile ?: return
        val g = Store.glance(this)
        tile.label = "Switchyard"
        if (g == null) {
            tile.state = Tile.STATE_INACTIVE
            tile.subtitle = if (Store.peers(this).isEmpty()) "not paired" else "offline"
        } else {
            val failed = g.needs.count { it.kind == "failed" }
            val down = g.probesDown.size
            val lit = !g.away && (failed > 0 || down > 0 || g.activeCount > 0)
            tile.state = if (lit) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
            tile.subtitle = when {
                g.away -> "offline"
                failed > 0 -> "$failed failed"
                down > 0 -> "$down down"
                g.activeCount > 0 && g.clearsIn > 0 -> "${g.activeCount} running · ~${approx(g.clearsIn)}"
                g.activeCount > 0 -> "${g.activeCount} running"
                else -> "all quiet"
            }
        }
        tile.updateTile()
    }

    @SuppressLint("StartActivityAndCollapseDeprecated")
    override fun onClick() {
        val i = Intent(this, MainActivity::class.java).setFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        if (Build.VERSION.SDK_INT >= 34) {
            startActivityAndCollapse(PendingIntent.getActivity(this, 0, i, PendingIntent.FLAG_IMMUTABLE))
        } else {
            @Suppress("DEPRECATION")
            startActivityAndCollapse(i)
        }
    }

    companion object {
        fun refresh(ctx: Context) {
            requestListeningState(ctx, ComponentName(ctx, LampTile::class.java))
        }
    }
}
