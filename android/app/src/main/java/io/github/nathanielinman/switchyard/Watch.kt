package io.github.nathanielinman.switchyard

import android.content.Context
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.util.concurrent.TimeUnit

/** Refreshes `/v1/glance` across paired hubs for the home widget and QS tile. */
class Watch(ctx: Context, params: WorkerParameters) : CoroutineWorker(ctx, params) {

    override suspend fun doWork(): Result {
        val peers = orderedPeers(Store.peers(applicationContext), Store.preferredUrl(applicationContext))
        if (peers.isEmpty()) return Result.success()
        val glance = withContext(Dispatchers.IO) {
            // A hub whose daemon is down only knows how things stood: another one first.
            var stale: Glance? = null
            for (ep in peers) {
                val g = runCatching { Api(ep).glance() }.getOrNull() ?: continue
                if (!g.away) return@withContext g
                stale = stale ?: g
            }
            stale
        }
        if (glance != null) Store.setGlance(applicationContext, glance) else Store.setGlanceAway(applicationContext)
        WidgetProvider.update(applicationContext)
        LampTile.refresh(applicationContext)
        return Result.success()
    }

    companion object {
        private const val PERIODIC = "watch"
        private const val ONCE = "watch-now"

        private val online = Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build()

        fun schedule(ctx: Context) {
            val req = PeriodicWorkRequestBuilder<Watch>(15, TimeUnit.MINUTES).setConstraints(online).build()
            WorkManager.getInstance(ctx).enqueueUniquePeriodicWork(PERIODIC, ExistingPeriodicWorkPolicy.KEEP, req)
        }

        fun now(ctx: Context) {
            val req = OneTimeWorkRequestBuilder<Watch>().setConstraints(online).build()
            WorkManager.getInstance(ctx).enqueueUniqueWork(ONCE, ExistingWorkPolicy.REPLACE, req)
        }
    }
}
