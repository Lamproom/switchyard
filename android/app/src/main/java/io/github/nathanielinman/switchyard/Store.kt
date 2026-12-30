package io.github.nathanielinman.switchyard

import android.content.Context
import android.content.SharedPreferences
import androidx.core.content.edit
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.builtins.MapSerializer
import kotlinx.serialization.builtins.serializer

/** Metadata remembered while watching a job so completion notices stay accurate. */
@Serializable
data class WatchedMeta(
    val id: String,
    val label: String,
    val since: Double,
    val peerUrl: String? = null,
    /** It was seen past the queue: one that was not and is gone never ran. */
    val started: Boolean = true,
) {
    /** What it is kept by: a task of the same name may be watched on several hubs. */
    val key: String get() = if (peerUrl == null) id else "$peerUrl $id"
}

/** Private app preferences (no cloud backup; tokens belong to this install only). */
object Store {
    private const val PEERS = "peers"
    private const val PREFERRED_URL = "preferred_url"
    private const val GLANCE = "glance"
    private const val WATCHED_JOBS = "watched_jobs"
    private const val WATCH_LINE = "watch_line"
    private const val WATCH_LINE_HUB = "watch_line_hub"
    private const val WATCH_LINE_BUSY = "watch_line_busy"

    private val peersSerializer = ListSerializer(PeerEndpoint.serializer())
    private val watchedSerializer = MapSerializer(String.serializer(), WatchedMeta.serializer())

    private class Cached<T>(val raw: String, val value: T)

    @Volatile private var cachedPeers: Cached<List<PeerEndpoint>>? = null
    @Volatile private var cachedGlance: Cached<Glance?>? = null
    @Volatile private var cachedWatched: Cached<Map<String, WatchedMeta>>? = null

    private fun prefs(ctx: Context): SharedPreferences =
        ctx.applicationContext.getSharedPreferences("switchyard", Context.MODE_PRIVATE)

    fun peers(ctx: Context): List<PeerEndpoint> {
        val raw = prefs(ctx).getString(PEERS, null) ?: return emptyList()
        val c = cachedPeers
        if (c != null && c.raw == raw) return c.value
        val decoded = runCatching { wireJson.decodeFromString(peersSerializer, raw) }.getOrDefault(emptyList())
        cachedPeers = Cached(raw, decoded)
        return decoded
    }

    fun upsertPeer(ctx: Context, peer: PeerEndpoint): List<PeerEndpoint> {
        val current = peers(ctx).toMutableList()
        val idx = current.indexOfFirst { it.url == peer.url }
        if (idx >= 0) current[idx] = peer else current.add(peer)
        savePeers(ctx, current)
        return current
    }

    fun removePeer(ctx: Context, url: String): List<PeerEndpoint> {
        val current = peers(ctx).filterNot { it.url == url }
        savePeers(ctx, current)
        if (preferredUrl(ctx) == url) setPreferredUrl(ctx, null)
        return current
    }

    private fun savePeers(ctx: Context, list: List<PeerEndpoint>) {
        val copy = list.toList()
        val raw = wireJson.encodeToString(peersSerializer, copy)
        cachedPeers = Cached(raw, copy)
        prefs(ctx).edit { putString(PEERS, raw) }
    }

    fun preferredUrl(ctx: Context): String? = prefs(ctx).getString(PREFERRED_URL, null)

    fun setPreferredUrl(ctx: Context, url: String?) = prefs(ctx).edit {
        if (url.isNullOrBlank()) remove(PREFERRED_URL) else putString(PREFERRED_URL, url)
    }

    fun glance(ctx: Context): Glance? {
        val raw = prefs(ctx).getString(GLANCE, null) ?: return null
        val c = cachedGlance
        if (c != null && c.raw == raw) return c.value
        val decoded = runCatching { wireJson.decodeFromString<Glance>(raw) }.getOrNull()
        cachedGlance = Cached(raw, decoded)
        return decoded
    }

    fun setGlance(ctx: Context, g: Glance) {
        val raw = wireJson.encodeToString(Glance.serializer(), g)
        cachedGlance = Cached(raw, g)
        prefs(ctx).edit { putString(GLANCE, raw) }
    }

    /** No hub answers: what is stored is how things stood, and says so. */
    fun setGlanceAway(ctx: Context) {
        val g = glance(ctx) ?: return
        if (g.away) return
        setGlance(ctx, g.copy(away = true, lamp = LampLine(state = "offline"), summary = "No hub answers"))
    }

    /** What is watched, by [WatchedMeta.key]. */
    fun watchedJobs(ctx: Context): Map<String, WatchedMeta> {
        val raw = prefs(ctx).getString(WATCHED_JOBS, null) ?: return emptyMap()
        val c = cachedWatched
        if (c != null && c.raw == raw) return c.value
        // Once they were stored by the task alone.
        val decoded = runCatching { wireJson.decodeFromString(watchedSerializer, raw) }.getOrDefault(emptyMap())
            .values.associateBy { it.key }
        cachedWatched = Cached(raw, decoded)
        return decoded
    }

    fun setWatchedJobs(ctx: Context, map: Map<String, WatchedMeta>) {
        val copy = map.values.associateBy { it.key }
        val raw = wireJson.encodeToString(watchedSerializer, copy)
        cachedWatched = Cached(raw, copy)
        prefs(ctx).edit { putString(WATCHED_JOBS, raw) }
    }

    @Synchronized
    fun addWatch(ctx: Context, meta: WatchedMeta) = setWatchedJobs(ctx, watchedJobs(ctx) + (meta.key to meta))

    /** Forgets what was watched on the hub at [url]. */
    @Synchronized
    fun dropWatchesOf(ctx: Context, url: String) = setWatchedJobs(ctx, watchedJobs(ctx).filterValues { it.peerUrl != url })

    /** Notes the watched runs that have left the queue. */
    @Synchronized
    fun markStarted(ctx: Context, keys: Set<String>) {
        val current = watchedJobs(ctx)
        if (current.none { (key, m) -> key in keys && !m.started }) return
        setWatchedJobs(ctx, current.mapValues { (key, m) -> if (key in keys) m.copy(started = true) else m })
    }

    /** Atomically removes [key] from watched jobs; returns true only for the caller that claimed it. */
    @Synchronized
    fun claimFinishedWatch(ctx: Context, key: String): Boolean {
        val current = watchedJobs(ctx).toMutableMap()
        if (current.remove(key) == null) return false
        setWatchedJobs(ctx, current)
        return true
    }

    fun watchLine(ctx: Context): Boolean = prefs(ctx).getBoolean(WATCH_LINE, false)

    /** The hub whose main line is watched. */
    fun watchLineHub(ctx: Context): String? = prefs(ctx).getString(WATCH_LINE_HUB, null)

    fun setWatchLine(ctx: Context, on: Boolean, hub: String? = null) = prefs(ctx).edit {
        putBoolean(WATCH_LINE, on)
        if (on && hub != null) putString(WATCH_LINE_HUB, hub) else remove(WATCH_LINE_HUB)
        remove(WATCH_LINE_BUSY)
    }

    /** Whether the main line of [hub] was seen busy since it is watched. Kept, as the service may not be. */
    fun lineBusy(ctx: Context, hub: String?): Boolean = prefs(ctx).getString(WATCH_LINE_BUSY, null) == (hub ?: "")

    fun setLineBusy(ctx: Context, hub: String?) {
        if (!lineBusy(ctx, hub)) prefs(ctx).edit { putString(WATCH_LINE_BUSY, hub ?: "") }
    }
}
