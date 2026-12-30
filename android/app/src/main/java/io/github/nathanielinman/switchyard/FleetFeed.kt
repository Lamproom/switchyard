package io.github.nathanielinman.switchyard

import android.content.Context
import android.os.SystemClock
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

data class FleetSnapshot(
    val activePeer: PeerEndpoint? = null,
    val offlinePeers: List<String> = emptyList(),
    val screen: Screen? = null,
    val problem: String? = null,
    val receivedAtMs: Long = 0L,
)

/**
 * Single process-wide `/v1/screen` poller shared by [Model] and [RunWatchService]
 * so foreground viewing and background run watching never duplicate HTTP loops.
 */
object FleetFeed {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val consumers = AtomicInteger(0)
    private val lock = Any()
    private var job: Job? = null
    @Volatile private var lastGeneration: Int = 0
    @Volatile private var backoffGen: Int = -1

    private val _updates = MutableStateFlow(FleetSnapshot())
    val updates: StateFlow<FleetSnapshot> = _updates

    fun retain(ctx: Context): AutoCloseable {
        val appCtx = ctx.applicationContext
        synchronized(lock) {
            if (consumers.incrementAndGet() == 1 || job?.isActive != true) {
                startLocked(appCtx)
            }
        }
        val closed = AtomicBoolean(false)
        return AutoCloseable {
            if (!closed.compareAndSet(false, true)) return@AutoCloseable
            synchronized(lock) {
                if (consumers.decrementAndGet() <= 0) {
                    consumers.set(0)
                    lastGeneration++
                    backoffGen = -1
                    job?.cancel()
                    job = null
                }
            }
        }
    }

    /** Restarts the shared loop immediately after peers or preferred hub change. */
    fun restart(ctx: Context) {
        val appCtx = ctx.applicationContext
        synchronized(lock) {
            if (consumers.get() > 0) {
                startLocked(appCtx)
            } else {
                lastGeneration++
                backoffGen = -1
            }
        }
    }

    /** Breaks out of error backoff immediately when the user resumes the app. */
    fun nudge(ctx: Context) {
        val appCtx = ctx.applicationContext
        synchronized(lock) {
            if (consumers.get() > 0 && backoffGen == lastGeneration) {
                startLocked(appCtx)
            }
        }
    }

    private fun startLocked(appCtx: Context) {
        lastGeneration++
        backoffGen = -1
        job?.cancel()
        val gen = lastGeneration
        job = scope.launch {
            runLoop(appCtx, gen)
        }
    }

    private suspend fun runLoop(ctx: Context, gen: Int) {
        var idx = 0
        var lastVersion: Long? = null
        var lastEtag: String? = null
        var lastPreferredProbe = SystemClock.elapsedRealtime()
        var backoffMs = 1_000L
        val offline = linkedSetOf<String>()
        // Hubs in a row that had no live screen: as many as are paired, and none has.
        var misses = 0

        while (currentCoroutineContext().isActive && gen == lastGeneration) {
            val ordered = orderedPeers(Store.peers(ctx), Store.preferredUrl(ctx))
            if (ordered.isEmpty()) {
                currentCoroutineContext().ensureActive()
                if (gen != lastGeneration) return
                _updates.value = FleetSnapshot(screen = null, problem = null)
                delay(2_000)
                continue
            }
            if (idx >= ordered.size) idx = 0

            // While on a fallback hub, probe the primary hub periodically so we return when it wakes.
            if (idx > 0 && SystemClock.elapsedRealtime() - lastPreferredProbe >= 30_000) {
                lastPreferredProbe = SystemClock.elapsedRealtime()
                val primary = ordered.first()
                val ok = runCatching { withContext(Dispatchers.IO) { Api(primary).hello() } }.getOrNull()?.daemonOk == true
                currentCoroutineContext().ensureActive()
                if (gen != lastGeneration) return
                if (ok) {
                    offline.remove(primary.displayName)
                    idx = 0
                    lastVersion = null
                    lastEtag = null
                    backoffMs = 1_000L
                    continue
                }
            }

            val endpoint = ordered[idx]
            try {
                currentCoroutineContext().ensureActive()
                if (gen != lastGeneration) return
                val res = Api(endpoint).screenConditional(after = lastVersion, etag = lastEtag)
                currentCoroutineContext().ensureActive()
                if (gen != lastGeneration) return
                when (res) {
                    ScreenResult.NotModified -> {
                        misses = 0
                        offline.remove(endpoint.displayName)
                        backoffMs = 1_000L
                        val cur = _updates.value
                        if (cur.activePeer?.url != endpoint.url || cur.problem != null || cur.offlinePeers != offline.toList()) {
                            _updates.value = cur.copy(
                                activePeer = endpoint,
                                offlinePeers = offline.toList(),
                                problem = null,
                            )
                        }
                    }
                    is ScreenResult.Updated -> {
                        val screen = res.screen
                        if (screen.wire > WIRE) {
                            _updates.value = _updates.value.copy(
                                problem = "${endpoint.displayName} speaks a newer wire version (${screen.wire}). Update this app.",
                            )
                            backoffDelay(gen, 10_000)
                            continue
                        }
                        // Its Switchyard is down and the screen is how it stood before:
                        // another hub may know better, and none is said to be live.
                        if (screen.away) {
                            misses++
                            offline += endpoint.displayName
                            val more = ordered.size > 1
                            if (more) idx = (idx + 1) % ordered.size
                            lastVersion = null
                            lastEtag = null
                            // Whichever screen stays, it goes with the hub it came from.
                            val kept = _updates.value.takeIf { more && it.screen != null }
                                ?: FleetSnapshot(activePeer = endpoint, screen = screen)
                            _updates.value = kept.copy(
                                offlinePeers = offline.toList(),
                                problem = "Switchyard is not running on ${endpoint.displayName}.",
                            )
                            backoffDelay(gen, backoffMs.coerceAtLeast(3_000).coerceAtMost(30_000))
                            backoffMs = (backoffMs * 2).coerceAtMost(30_000)
                            continue
                        }
                        misses = 0
                        offline.remove(endpoint.displayName)
                        backoffMs = 1_000L
                        lastVersion = screen.version
                        lastEtag = res.etag
                        _updates.value = FleetSnapshot(
                            activePeer = endpoint,
                            offlinePeers = offline.toList(),
                            screen = screen,
                            problem = null,
                            receivedAtMs = SystemClock.elapsedRealtime(),
                        )
                    }
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: ApiError) {
                currentCoroutineContext().ensureActive()
                if (gen != lastGeneration) return
                misses++
                offline += if (e.status == 401) "${endpoint.displayName} (re-pair)" else endpoint.displayName
                if (ordered.size > 1) {
                    idx = (idx + 1) % ordered.size
                    lastVersion = null
                    lastEtag = null
                    _updates.value = _updates.value.copy(offlinePeers = offline.toList(), problem = e.message)
                    backoffDelay(gen, backoffMs.coerceAtMost(10_000))
                } else {
                    _updates.value = _updates.value.copy(
                        offlinePeers = offline.toList(),
                        problem = e.message ?: "Hub refused connection.",
                    )
                    backoffDelay(gen, backoffMs.coerceAtLeast(4_000).coerceAtMost(30_000))
                }
                backoffMs = (backoffMs * 2).coerceAtMost(30_000)
            } catch (e: Exception) {
                currentCoroutineContext().ensureActive()
                if (gen != lastGeneration) return
                offline += endpoint.displayName
                misses++
                if (ordered.size > 1) {
                    idx = (idx + 1) % ordered.size
                    lastVersion = null
                    lastEtag = null
                    _updates.value = _updates.value.copy(
                        offlinePeers = offline.toList(),
                        problem = when {
                            misses >= ordered.size -> "No paired hub is up."
                            _updates.value.screen == null -> "Trying next hub…"
                            // Out of reach before, and not in reach yet.
                            else -> _updates.value.problem
                        },
                    )
                    backoffDelay(gen, backoffMs.coerceAtMost(10_000))
                } else {
                    _updates.value = _updates.value.copy(
                        offlinePeers = offline.toList(),
                        problem = e.message ?: "Can't reach hub.",
                    )
                    backoffDelay(gen, backoffMs.coerceAtLeast(3_000).coerceAtMost(30_000))
                }
                backoffMs = (backoffMs * 2).coerceAtMost(30_000)
            }
        }
    }

    private suspend fun backoffDelay(gen: Int, ms: Long) {
        synchronized(lock) {
            if (gen == lastGeneration) backoffGen = gen
        }
        try {
            delay(ms)
        } finally {
            synchronized(lock) {
                if (backoffGen == gen) backoffGen = -1
            }
        }
    }
}
