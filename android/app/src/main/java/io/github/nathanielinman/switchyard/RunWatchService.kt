package io.github.nathanielinman.switchyard

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.math.roundToInt

/** Result of evaluating watched jobs against a newly received [Screen]. */
data class WatchEvent(
    val id: String,
    val label: String,
    val outcome: String,
    val detail: String,
    val ok: Boolean,
)

/**
 * Pure completion detector shared by [RunWatchService] and unit tests.
 * Checks `screen.recent` first (handles `exec.*` jobs that vanish from `tasks`
 * immediately upon finishing), then falls back to phase transitions on `tasks`.
 */
fun detectFinishedJobs(
    watched: Map<String, WatchedMeta>,
    screen: Screen,
): List<WatchEvent> {
    if (watched.isEmpty()) return emptyList()
    val out = mutableListOf<WatchEvent>()
    for ((id, meta) in watched) {
        val recent = screen.recent
            .filter { it.task == id && it.ended >= meta.since - 2.0 }
            .maxByOrNull { it.ended }
        if (recent != null) {
            val ok = recent.outcome == "ok"
            val took = duration(recent.ended - recent.started)
            val detail = when {
                ok -> "finished in $took" + (recent.place?.let { " on $it" } ?: "")
                !recent.error.isNullOrBlank() -> "exit ${recent.code}: ${recent.error}"
                else -> "${recent.outcome} (exit ${recent.code}) after $took"
            }
            out += WatchEvent(id, meta.label.ifBlank { recent.label }, recent.outcome, detail, ok)
            continue
        }
        val task = screen.task(id)
        if (task != null && !task.active && task.since >= meta.since - 2.0) {
            val ok = task.phase == "ok" || (task.phase == "idle" && task.last?.outcome == "ok")
            val outcome = if (task.phase == "failed" || task.last?.outcome == "failed") "failed" else task.last?.outcome ?: task.phase
            val detail = when {
                !task.errorText.isNullOrBlank() -> task.errorText
                !task.statusLine.isBlank() -> task.statusLine
                else -> outcome
            }
            out += WatchEvent(id, meta.label.ifBlank { task.label }, outcome, detail, ok)
        }
    }
    return out
}

/**
 * Foreground service that follows paired Switchyard hubs while you explicitly
 * watch one or more running jobs or the active main line, posting live progress
 * and a high-priority notification when the watched work finishes or fails.
 */
class RunWatchService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var running = false
    @Volatile private var lastNotifKey: List<Any?>? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        Notices.channels(this)
        if (intent?.action == ACTION_STOP) {
            Store.setWatchedJobs(this, emptyMap())
            Store.setWatchLine(this, false)
            stopSelf()
            return START_NOT_STICKY
        }
        val jobs = Store.watchedJobs(this)
        val line = Store.watchLine(this)
        if (jobs.isEmpty() && !line) {
            stopSelf()
            return START_NOT_STICKY
        }
        val initial = buildProgressNotification(jobs, line, FleetFeed.updates.value.screen)
        lastNotifKey = null
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(PROGRESS_ID, initial, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            startForeground(PROGRESS_ID, initial)
        }
        if (!running) {
            running = true
            scope.launch { watchLoop() }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        running = false
        scope.cancel()
        super.onDestroy()
    }

    private suspend fun watchLoop() {
        var sawLineBusy = false
        var lastPeerUrl: String? = null
        val vanishedAt = HashMap<String, Double>()
        val lease = FleetFeed.retain(this)
        try {
            FleetFeed.updates.collect { snap ->
                val jobs = Store.watchedJobs(this)
                val watchLine = Store.watchLine(this)
                if (jobs.isEmpty() && !watchLine) {
                    stopSelf()
                    return@collect
                }
                if (Store.peers(this).isEmpty()) {
                    stopSelf()
                    return@collect
                }
                val screen = snap.screen ?: return@collect
                val peerUrl = snap.activePeer?.url
                val peerChanged = peerUrl != lastPeerUrl
                if (peerChanged) {
                    vanishedAt.clear()
                    lastPeerUrl = peerUrl
                }
                val finished = detectFinishedJobs(jobs, screen)
                for (ev in finished) {
                    if (Store.claimFinishedWatch(this, ev.id)) {
                        Notices.jobFinished(this, ev)
                        vanishedAt.remove(ev.id)
                    }
                }
                // Expire vanished ephemeral exec.* watches missing from both tasks and recent for > 30s
                // only while connected cleanly to the same hub (never during failover).
                if (snap.problem == null && !peerChanged) {
                    val afterDone = Store.watchedJobs(this)
                    for ((id, meta) in afterDone) {
                        if (!id.startsWith("exec.")) continue
                        if (meta.peerUrl != null && meta.peerUrl != peerUrl) continue
                        val present = screen.task(id) != null || screen.recent.any { it.task == id }
                        if (present) {
                            vanishedAt.remove(id)
                        } else {
                            val firstSeen = vanishedAt.getOrPut(id) { screen.now }
                            if (screen.now - firstSeen >= 30.0) {
                                Store.claimFinishedWatch(this, id)
                                vanishedAt.remove(id)
                            }
                        }
                    }
                }
                val remaining = Store.watchedJobs(this)
                var lineStillOn = Store.watchLine(this)
                if (lineStillOn) {
                    val busy = screen.headline.active + screen.headline.queued > 0
                    if (busy) {
                        sawLineBusy = true
                    } else if (sawLineBusy) {
                        lineStillOn = false
                        Store.setWatchLine(this, false)
                        Notices.lineCleared(this, screen)
                    }
                }
                if (remaining.isEmpty() && !lineStillOn) {
                    stopSelf()
                    return@collect
                }
                val (title, body, pct) = progressContent(remaining, lineStillOn, screen)
                val notifKey = listOf(title, body, pct, lineStillOn, remaining.isEmpty())
                if (notifKey != lastNotifKey) {
                    lastNotifKey = notifKey
                    val nm = NotificationManagerCompat.from(this)
                    if (hasNotifyPermission()) {
                        nm.notify(PROGRESS_ID, buildProgressNotification(title, body, pct, lineStillOn && remaining.isEmpty()))
                    }
                }
            }
        } finally {
            lease.close()
        }
    }

    private fun hasNotifyPermission(): Boolean =
        checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED

    private fun progressContent(
        watched: Map<String, WatchedMeta>,
        watchLine: Boolean,
        screen: Screen?,
    ): Triple<String, String, Int?> {
        val title: String
        val body: String
        var pct: Int? = null
        if (watched.isNotEmpty()) {
            val first = watched.entries.first().value
            val job = screen?.depots?.flatMap { it.jobs }?.firstOrNull { it.id == first.id }
            val task = screen?.task(first.id)
            title = if (watched.size == 1) "Watching ${first.label}" else "Watching ${watched.size} runs"
            val parts = buildList {
                job?.step?.let(::add)
                task?.place?.let { add("on $it") }
                if (screen != null && job?.since != null) add(clock(screen.now - job.since))
                job?.progress?.let { p ->
                    pct = (p.coerceIn(0.0, 1.0) * 100.0).roundToInt()
                }
            }
            body = parts.joinToString(" · ").ifEmpty { "Waiting for updates…" }
        } else {
            val active = screen?.headline?.active ?: 0
            val queued = screen?.headline?.queued ?: 0
            title = if (active + queued > 0) "Watching main line ($active running)" else "Watching main line"
            body = screen?.headline?.summary?.ifBlank { "Waiting for jobs to finish…" } ?: if (watchLine) "Connecting to fleet…" else ""
        }
        return Triple(title, body, pct)
    }

    private fun buildProgressNotification(
        watched: Map<String, WatchedMeta>,
        watchLine: Boolean,
        screen: Screen?,
    ): android.app.Notification {
        val (title, body, pct) = progressContent(watched, watchLine, screen)
        return buildProgressNotification(title, body, pct, watchLine && watched.isEmpty())
    }

    private fun buildProgressNotification(
        title: String,
        body: String,
        pct: Int?,
        indeterminate: Boolean,
    ): android.app.Notification {
        val openApp = PendingIntent.getActivity(
            this,
            100,
            Intent(this, MainActivity::class.java).setFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getBroadcast(
            this,
            101,
            Intent(this, WatchActionReceiver::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val b = NotificationCompat.Builder(this, Notices.WATCH)
            .setSmallIcon(R.drawable.ic_signal)
            .setColor(0xffebcb8b.toInt())
            .setContentTitle(title)
            .setContentText(body)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(openApp)
            .addAction(0, "Stop watching", stop)
        if (pct != null) {
            b.setProgress(100, pct, false)
        } else if (indeterminate) {
            b.setProgress(100, 0, true)
        }
        return b.build()
    }

    companion object {
        const val ACTION_STOP = "io.github.nathanielinman.switchyard.STOP_WATCH"
        private const val PROGRESS_ID = 4200

        fun sync(ctx: Context) {
            val hasWork = Store.watchedJobs(ctx).isNotEmpty() || Store.watchLine(ctx)
            val intent = Intent(ctx, RunWatchService::class.java)
            if (hasWork) {
                runCatching { ctx.startForegroundService(intent) }
            } else {
                ctx.stopService(intent)
            }
        }
    }
}

class WatchActionReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, intent: Intent?) {
        if (intent?.action == RunWatchService.ACTION_STOP) {
            Store.setWatchedJobs(ctx, emptyMap())
            Store.setWatchLine(ctx, false)
            ctx.stopService(Intent(ctx, RunWatchService::class.java))
        }
    }
}

object Notices {
    const val WATCH = "watch"
    const val DONE = "done"
    const val EXTRA_LOG_TASK = "log_task"

    fun channels(ctx: Context) {
        val nm = ctx.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(WATCH, "Active run watch", NotificationManager.IMPORTANCE_LOW).apply {
                description = "Live progress while watching a build or the main line"
            },
        )
        nm.createNotificationChannel(
            NotificationChannel(DONE, "Run finished", NotificationManager.IMPORTANCE_HIGH).apply {
                description = "Alerts when a watched run or main line completes or fails"
            },
        )
    }

    fun jobFinished(ctx: Context, ev: WatchEvent) {
        if (ctx.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) return
        val openLog = Intent(ctx, MainActivity::class.java)
            .setFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            .putExtra(EXTRA_LOG_TASK, ev.id)
        val pi = PendingIntent.getActivity(
            ctx,
            ev.id.hashCode(),
            openLog,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val color = if (ev.ok) 0xffa3be8c.toInt() else 0xffbf616a.toInt()
        val title = if (ev.ok) "Done: ${ev.label}" else "Failed: ${ev.label}"
        val n = NotificationCompat.Builder(ctx, DONE)
            .setSmallIcon(R.drawable.ic_signal)
            .setColor(color)
            .setContentTitle(title)
            .setContentText(ev.detail)
            .setStyle(NotificationCompat.BigTextStyle().bigText(ev.detail))
            .setAutoCancel(true)
            .setContentIntent(pi)
            .build()
        NotificationManagerCompat.from(ctx).notify(ev.id.hashCode(), n)
    }

    fun lineCleared(ctx: Context, screen: Screen) {
        if (ctx.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) return
        val openApp = PendingIntent.getActivity(
            ctx,
            4201,
            Intent(ctx, MainActivity::class.java).setFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val failed = screen.needs.count { it.kind == "failed" }
        val text = if (failed > 0) "Main line is idle ($failed failed task${if (failed == 1) "" else "s"})." else "Main line is idle."
        val color = if (failed > 0) 0xffbf616a.toInt() else 0xffa3be8c.toInt()
        val n = NotificationCompat.Builder(ctx, DONE)
            .setSmallIcon(R.drawable.ic_signal)
            .setColor(color)
            .setContentTitle("Main line cleared")
            .setContentText(text)
            .setAutoCancel(true)
            .setContentIntent(openApp)
            .build()
        NotificationManagerCompat.from(ctx).notify(4201, n)
    }
}
