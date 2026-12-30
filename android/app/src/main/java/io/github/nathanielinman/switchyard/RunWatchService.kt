package io.github.nathanielinman.switchyard

import android.annotation.SuppressLint
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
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
    /** Where it ran, for its log. */
    val hub: String? = null,
    /** The watch it ends ([WatchedMeta.key]). */
    val key: String = id,
) {
    val title: String
        get() = when {
            ok -> "Done: $label"
            outcome == UNQUEUED -> "Taken off the queue: $label"
            outcome == "stopped" -> "Stopped: $label"
            else -> "Failed: $label"
        }
}

/** The outcome of a watched run that left the queue and never began. */
const val UNQUEUED = "unqueued"

/** Whether it is watched on [hub]. */
fun WatchedMeta.isOn(hub: String?) = peerUrl == null || hub == null || peerUrl == hub

/** What of it is watched on [hub], by task. */
fun Map<String, WatchedMeta>.onHub(hub: String?): Map<String, WatchedMeta> =
    values.filter { it.isOn(hub) }.associateBy { it.id }

private fun waits(phase: String) = phase == "queued" || phase == "waiting"

/** The watches on [hub] whose run its [screen] shows past the queue, by [WatchedMeta.key]. */
fun startedJobs(watched: Map<String, WatchedMeta>, screen: Screen, hub: String? = null): Set<String> =
    watched.onHub(hub).values
        .filter { meta -> screen.task(meta.id)?.let { it.active && !waits(it.phase) } == true }
        .mapTo(HashSet()) { it.key }

/**
 * Pure completion detector shared by [RunWatchService] and unit tests.
 * Checks `screen.recent` first (handles `exec.*` jobs that vanish from `tasks`
 * immediately upon finishing), then falls back to phase transitions on `tasks`.
 * A run watched on another hub than [hub] is left alone.
 */
fun detectFinishedJobs(
    watched: Map<String, WatchedMeta>,
    screen: Screen,
    hub: String? = null,
): List<WatchEvent> {
    val out = mutableListOf<WatchEvent>()
    for ((id, meta) in watched.onHub(hub)) {
        val on = meta.peerUrl ?: hub
        val task = screen.task(id)
        // A little leeway for the clocks, but not to take the run before for
        // one that is still going or has not begun.
        val from = if (task?.active == true || !meta.started) meta.since else meta.since - 2.0
        val recent = screen.recent
            .filter { it.task == id && it.ended > from }
            .maxByOrNull { it.ended }
        if (recent != null) {
            val ok = recent.outcome == "ok"
            val took = duration(recent.ended - recent.started)
            val detail = when {
                ok -> "finished in $took" + (recent.place?.let { " on $it" } ?: "")
                !recent.error.isNullOrBlank() -> "exit ${recent.code}: ${recent.error}"
                else -> "${recent.outcome} (exit ${recent.code}) after $took"
            }
            out += WatchEvent(id, meta.label.ifBlank { recent.label }, recent.outcome, detail, ok, on, meta.key)
            continue
        }
        if (task == null || task.active) continue
        if (!meta.started && (task.last?.at ?: 0.0) <= from) {
            // No run of it was recorded since: how the task stands is of an earlier one.
            out += WatchEvent(id, meta.label.ifBlank { task.label }, UNQUEUED, "It never started.", false, on, meta.key)
            continue
        }
        val last = task.last?.takeIf { it.at > from }
        if (last != null && task.phase == "failed" && last.outcome != "failed") {
            // It is red again for a failure from before the run that was watched.
            out += WatchEvent(id, meta.label.ifBlank { task.label }, last.outcome, last.message ?: last.outcome, last.outcome == "ok", on, meta.key)
        } else if (last != null || task.since >= from) {
            val ok = task.phase == "ok" || (task.phase == "idle" && task.last?.outcome == "ok")
            val outcome = if (task.phase == "failed" || task.last?.outcome == "failed") "failed" else task.last?.outcome ?: task.phase
            val detail = when {
                !task.errorText.isNullOrBlank() -> task.errorText
                !task.statusLine.isBlank() -> task.statusLine
                else -> outcome
            }
            out += WatchEvent(id, meta.label.ifBlank { task.label }, outcome, detail, ok, on, meta.key)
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
    /** One at a time: the feed and the hubs it does not follow both report here. */
    @OptIn(ExperimentalCoroutinesApi::class)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default.limitedParallelism(1))
    private var running = false
    @Volatile private var lastNotifKey: List<Any?>? = null

    /** The latest start: a stop for an older one leaves the service up. */
    @Volatile private var startId = 0

    /** Watched `exec.*` jobs that a hub no longer shows, and since when. */
    private val vanishedAt = HashMap<String, Double>()

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        this.startId = startId
        Notices.channels(this)
        if (intent?.action == ACTION_STOP) {
            Store.setWatchedJobs(this, emptyMap())
            Store.setWatchLine(this, false)
            stopSelf()
            return START_NOT_STICKY
        }
        val jobs = Store.watchedJobs(this)
        val line = Store.watchLine(this)
        // Before anything else, also when what was watched has ended by now:
        // Android crashes an app whose service was started for this and does not.
        val initial = buildProgressNotification(jobs, line, watchedScreen(jobs, FleetFeed.updates.value))
        lastNotifKey = null
        try {
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(PROGRESS_ID, initial, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
            } else {
                startForeground(PROGRESS_ID, initial)
            }
        } catch (e: IllegalStateException) {
            // Its hours for today are used up (see onTimeout), or it was started
            // again behind the user's back: the next tap on Watch starts it.
            stopSelf()
            return START_NOT_STICKY
        }
        if (jobs.isEmpty() && !line) {
            stopSelf(startId)
            return START_NOT_STICKY
        }
        if (!running) {
            running = true
            scope.launch { watchLoop() }
            scope.launch { askOtherHubs() }
        }
        return START_STICKY
    }

    /**
     * Android 15 gives a service of this type 6 hours a day, then crashes an
     * app that does not stop it.
     */
    override fun onTimeout(startId: Int, fgsType: Int) {
        Store.setWatchedJobs(this, emptyMap())
        Store.setWatchLine(this, false)
        Notices.watchTimedOut(this)
        stopSelf()
    }

    override fun onDestroy() {
        running = false
        scope.cancel()
        super.onDestroy()
    }

    private suspend fun watchLoop() {
        var lastHub: String? = null
        val lease = FleetFeed.retain(this)
        try {
            FleetFeed.updates.collect { snap ->
                val screen = snap.screen
                val hub = snap.activePeer?.url
                if (screen != null && snap.problem == null) {
                    judge(hub, screen, steady = hub == lastHub)
                    lastHub = hub
                }
                show(snap)
            }
        } finally {
            lease.close()
        }
    }

    /**
     * A watch belongs to the hub it was set on. While the feed follows another
     * one (that hub missed a request, or a preferred one came back), it is asked
     * itself, or its end would go unsaid.
     */
    private suspend fun askOtherHubs() {
        while (true) {
            delay(15_000)
            val followed = FleetFeed.updates.value.activePeer?.url
            val hubs = Store.watchedJobs(this).values.mapNotNull { it.peerUrl } + listOfNotNull(Store.watchLineHub(this))
            for (ep in Store.peers(this).filter { it.url != followed && it.url in hubs }) {
                val screen = withContext(Dispatchers.IO) { runCatching { Api(ep).screen() }.getOrNull() } ?: continue
                if (!screen.away) judge(ep.url, screen, steady = true)
            }
            show(FleetFeed.updates.value)
        }
    }

    /** What is watched on [hub] and has ended, by its [screen], is announced. */
    private fun judge(hub: String?, screen: Screen, steady: Boolean) {
        Store.markStarted(this, startedJobs(Store.watchedJobs(this), screen, hub))
        for (ev in detectFinishedJobs(Store.watchedJobs(this), screen, hub)) {
            if (Store.claimFinishedWatch(this, ev.key)) Notices.jobFinished(this, ev)
            vanishedAt.remove(ev.key)
        }
        // Expire vanished ephemeral exec.* watches missing from the tasks for > 30s, only while
        // connected cleanly to the same hub (never during failover). A run of it that is still
        // among the recent ones is from before: one since then was announced above.
        if (steady) {
            for ((id, meta) in Store.watchedJobs(this).onHub(hub)) {
                if (!id.startsWith("exec.")) continue
                if (screen.task(id) != null) {
                    vanishedAt.remove(meta.key)
                } else if (screen.now - vanishedAt.getOrPut(meta.key) { screen.now } >= 30.0) {
                    vanishedAt.remove(meta.key)
                    if (Store.claimFinishedWatch(this, meta.key) && !meta.started) {
                        Notices.jobFinished(this, WatchEvent(id, meta.label, UNQUEUED, "It never started.", false, hub, meta.key))
                    }
                }
            }
        } else {
            vanishedAt.clear()
        }
        val lineHub = Store.watchLineHub(this)
        if (Store.watchLine(this) && (lineHub == null || lineHub == hub)) {
            if (screen.headline.active + screen.headline.queued > 0) {
                Store.setLineBusy(this, hub)
            } else if (Store.lineBusy(this, hub)) {
                Store.setWatchLine(this, false)
                Notices.lineCleared(this, screen)
            }
        }
    }

    /** The ongoing notice as things stand, or the end of the service. */
    private fun show(snap: FleetSnapshot) {
        val jobs = Store.watchedJobs(this)
        val line = Store.watchLine(this)
        if ((jobs.isEmpty() && !line) || Store.peers(this).isEmpty()) {
            // Not when it was just started again: that start has yet to be answered.
            stopSelf(startId)
            return
        }
        val (title, body, pct) = progressContent(jobs, line, watchedScreen(jobs, snap))
        val notifKey = listOf(title, body, pct, line, jobs.isEmpty())
        if (notifKey != lastNotifKey) {
            lastNotifKey = notifKey
            Notices.post(this, PROGRESS_ID, buildProgressNotification(title, body, pct, line && jobs.isEmpty()))
        }
    }

    /** The followed hub's screen, when what the notice is about is watched there: another hub's says nothing of it. */
    private fun watchedScreen(jobs: Map<String, WatchedMeta>, snap: FleetSnapshot): Screen? {
        val on = if (jobs.isEmpty()) Store.watchLineHub(this) else jobs.values.first().peerUrl
        return snap.screen.takeIf { on == null || on == snap.activePeer?.url }
    }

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
    ): Notification {
        val (title, body, pct) = progressContent(watched, watchLine, screen)
        return buildProgressNotification(title, body, pct, watchLine && watched.isEmpty())
    }

    private fun buildProgressNotification(
        title: String,
        body: String,
        pct: Int?,
        indeterminate: Boolean,
    ): Notification {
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
    const val EXTRA_LOG_TITLE = "log_title"
    const val EXTRA_LOG_HUB = "log_hub"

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

    /** Unless notices are off. (The permission itself exists only from Android 13.) */
    @SuppressLint("MissingPermission")
    fun post(ctx: Context, id: Int, n: Notification) {
        val nm = NotificationManagerCompat.from(ctx)
        if (nm.areNotificationsEnabled()) nm.notify(id, n)
    }

    fun watchTimedOut(ctx: Context) {
        val openApp = PendingIntent.getActivity(
            ctx,
            4202,
            Intent(ctx, MainActivity::class.java).setFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val text = "Android allows 6 hours a day. Tap Watch again to go on."
        val n = NotificationCompat.Builder(ctx, DONE)
            .setSmallIcon(R.drawable.ic_signal)
            .setColor(0xffebcb8b.toInt())
            .setContentTitle("Stopped watching")
            .setContentText(text)
            .setAutoCancel(true)
            .setContentIntent(openApp)
            .build()
        post(ctx, 4202, n)
    }

    fun jobFinished(ctx: Context, ev: WatchEvent) {
        val openLog = Intent(ctx, MainActivity::class.java)
            .setFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            .putExtra(EXTRA_LOG_TASK, ev.id)
            .putExtra(EXTRA_LOG_TITLE, ev.label)
            .putExtra(EXTRA_LOG_HUB, ev.hub)
        val pi = PendingIntent.getActivity(
            ctx,
            ev.key.hashCode(),
            openLog,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val color = when {
            ev.ok -> 0xffa3be8c
            ev.outcome == "stopped" || ev.outcome == UNQUEUED -> 0xffebcb8b
            else -> 0xffbf616a
        }.toInt()
        val n = NotificationCompat.Builder(ctx, DONE)
            .setSmallIcon(R.drawable.ic_signal)
            .setColor(color)
            .setContentTitle(ev.title)
            .setContentText(ev.detail)
            .setStyle(NotificationCompat.BigTextStyle().bigText(ev.detail))
            .setAutoCancel(true)
            .setContentIntent(pi)
            .build()
        post(ctx, ev.key.hashCode(), n)
    }

    fun lineCleared(ctx: Context, screen: Screen) {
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
        post(ctx, 4201, n)
    }
}
