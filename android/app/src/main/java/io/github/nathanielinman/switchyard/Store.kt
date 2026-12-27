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
)

/** Private app preferences (no cloud backup; tokens belong to this install only). */
object Store {
    private const val PEERS = "peers"
    private const val PREFERRED_URL = "preferred_url"
    private const val GLANCE = "glance"
    private const val WATCHED_JOBS = "watched_jobs"
    private const val WATCH_LINE = "watch_line"

    private fun prefs(ctx: Context): SharedPreferences =
        ctx.applicationContext.getSharedPreferences("switchyard", Context.MODE_PRIVATE)

    fun peers(ctx: Context): List<PeerEndpoint> {
        val raw = prefs(ctx).getString(PEERS, null) ?: return emptyList()
        return runCatching {
            wireJson.decodeFromString(ListSerializer(PeerEndpoint.serializer()), raw)
        }.getOrDefault(emptyList())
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

    private fun savePeers(ctx: Context, list: List<PeerEndpoint>) = prefs(ctx).edit {
        putString(PEERS, wireJson.encodeToString(ListSerializer(PeerEndpoint.serializer()), list))
    }

    fun preferredUrl(ctx: Context): String? = prefs(ctx).getString(PREFERRED_URL, null)

    fun setPreferredUrl(ctx: Context, url: String?) = prefs(ctx).edit {
        if (url.isNullOrBlank()) remove(PREFERRED_URL) else putString(PREFERRED_URL, url)
    }

    fun glance(ctx: Context): Glance? =
        prefs(ctx).getString(GLANCE, null)?.let { runCatching { wireJson.decodeFromString<Glance>(it) }.getOrNull() }

    fun setGlance(ctx: Context, g: Glance) = prefs(ctx).edit {
        putString(GLANCE, wireJson.encodeToString(Glance.serializer(), g))
    }

    fun watchedJobs(ctx: Context): Map<String, WatchedMeta> {
        val raw = prefs(ctx).getString(WATCHED_JOBS, null) ?: return emptyMap()
        return runCatching {
            wireJson.decodeFromString(MapSerializer(String.serializer(), WatchedMeta.serializer()), raw)
        }.getOrDefault(emptyMap())
    }

    fun setWatchedJobs(ctx: Context, map: Map<String, WatchedMeta>) = prefs(ctx).edit {
        putString(WATCHED_JOBS, wireJson.encodeToString(MapSerializer(String.serializer(), WatchedMeta.serializer()), map))
    }

    /** Atomically removes [id] from watched jobs; returns true only for the caller that claimed it. */
    @Synchronized
    fun claimFinishedWatch(ctx: Context, id: String): Boolean {
        val current = watchedJobs(ctx).toMutableMap()
        if (current.remove(id) == null) return false
        setWatchedJobs(ctx, current)
        return true
    }

    fun watchLine(ctx: Context): Boolean = prefs(ctx).getBoolean(WATCH_LINE, false)

    fun setWatchLine(ctx: Context, on: Boolean) = prefs(ctx).edit {
        putBoolean(WATCH_LINE, on)
    }
}
