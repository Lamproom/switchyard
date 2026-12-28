package io.github.nathanielinman.switchyard

import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.decodeFromStream
import java.io.IOException
import java.net.ConnectException
import java.net.HttpURLConnection
import java.net.NoRouteToHostException
import java.net.SocketTimeoutException
import java.net.URI
import java.net.URLDecoder
import java.net.URLEncoder
import java.net.UnknownHostException

class ApiError(val status: Int, message: String) : IOException(message)

class Unreachable(message: String, cause: Throwable) : IOException(message, cause)

/** A paired Switchyard host serving the read-only viewer API (`yard serve`). */
@Serializable
data class PeerEndpoint(
    val url: String,
    val token: String,
    val name: String = "",
) {
    val host: String get() = runCatching { URI(url).authority }.getOrNull() ?: url
    val displayName: String get() = name.ifBlank { host }
    val plain: Boolean get() = url.startsWith("http://")

    companion object {
        /** Parses `switchyard://pair?url=...&token=...(&name=...)`. */
        fun parse(link: String): PeerEndpoint? {
            val uri = runCatching { URI(link.trim()) }.getOrNull() ?: return null
            if (uri.scheme != "switchyard" || uri.host != "pair") return null
            val params = (uri.rawQuery ?: return null).split('&').mapNotNull {
                val (k, v) = it.split('=', limit = 2).takeIf { p -> p.size == 2 } ?: return@mapNotNull null
                k to URLDecoder.decode(v, "UTF-8")
            }.toMap()
            val url = params["url"]?.trimEnd('/') ?: return null
            val token = params["token"] ?: return null
            if (!(url.startsWith("http://") || url.startsWith("https://")) || token.length < 32) return null
            val name = params["name"]?.trim().orEmpty()
            return PeerEndpoint(url, token, name)
        }
    }
}

/** Result of a conditional `GET /v1/screen`. */
sealed class ScreenResult {
    data class Updated(val screen: Screen, val etag: String?) : ScreenResult()
    data object NotModified : ScreenResult()
}

/** Read-only HTTP/HTTPS client for `yard serve`. Every call blocks; invoke off main thread. */
@OptIn(ExperimentalSerializationApi::class)
class Api(private val endpoint: PeerEndpoint) {

    fun hello(): Hello = getStream("/v1/hello", readTimeoutMs = 8_000) { stream ->
        wireJson.decodeFromStream(stream)
    }

    fun screen(after: Long? = null, readTimeoutMs: Int = if (after == null) 12_000 else 35_000): Screen {
        val path = if (after == null) "/v1/screen" else "/v1/screen?after=$after"
        return getStream(path, readTimeoutMs) { stream -> wireJson.decodeFromStream(stream) }
    }

    fun screenConditional(
        after: Long? = null,
        etag: String? = null,
        readTimeoutMs: Int = if (after == null) 12_000 else 35_000,
    ): ScreenResult {
        val path = if (after == null) "/v1/screen" else "/v1/screen?after=$after"
        val url = URI(endpoint.url + path).toURL()
        val conn = url.openConnection() as HttpURLConnection
        var okKeepAlive = false
        try {
            conn.requestMethod = "GET"
            conn.connectTimeout = 5_000
            conn.readTimeout = readTimeoutMs
            conn.useCaches = false
            conn.setRequestProperty("Authorization", "Bearer ${endpoint.token}")
            conn.setRequestProperty("Accept", "application/json")
            if (!etag.isNullOrBlank()) {
                conn.setRequestProperty("If-None-Match", etag)
            }
            val status = conn.responseCode
            if (status == HttpURLConnection.HTTP_NOT_MODIFIED) {
                runCatching { conn.inputStream?.close() }
                okKeepAlive = true
                return ScreenResult.NotModified
            }
            if (status !in 200..299) {
                val text = conn.errorStream?.use { it.readBytes().decodeToString() }.orEmpty()
                val message = runCatching {
                    wireJson.decodeFromString<Map<String, String>>(text)["error"]
                }.getOrNull()
                throw ApiError(status, message ?: "${endpoint.displayName} answered $status.")
            }
            val nextTag = conn.getHeaderField("ETag")
            val decoded = conn.inputStream.buffered().use { wireJson.decodeFromStream<Screen>(it) }
            okKeepAlive = true
            return ScreenResult.Updated(decoded, nextTag)
        } catch (e: UnknownHostException) {
            throw Unreachable("Can't find ${url.host}.", e)
        } catch (e: ConnectException) {
            throw Unreachable("${endpoint.displayName} isn't answering.", e)
        } catch (e: NoRouteToHostException) {
            throw Unreachable("Can't reach ${endpoint.displayName}.", e)
        } catch (e: SocketTimeoutException) {
            throw Unreachable("${endpoint.displayName} timed out.", e)
        } finally {
            if (!okKeepAlive) conn.disconnect()
        }
    }

    fun glance(): Glance = getStream("/v1/glance", readTimeoutMs = 10_000) { stream ->
        wireJson.decodeFromStream(stream)
    }

    fun history(task: String? = null, limit: Int? = null): HistoryData {
        val params = buildList {
            if (!task.isNullOrBlank()) add("task=" + URLEncoder.encode(task, "UTF-8"))
            if (limit != null) add("limit=$limit")
        }
        val path = if (params.isEmpty()) "/v1/history" else "/v1/history?" + params.joinToString("&")
        return getStream(path, readTimeoutMs = 20_000) { stream -> wireJson.decodeFromStream(stream) }
    }

    fun log(id: String, run: Long? = null, from: Long? = null): LogReply {
        val encoded = URLEncoder.encode(id, "UTF-8").replace("+", "%20")
        val params = buildList {
            if (run != null) add("run=$run")
            if (from != null) add("from=$from")
        }
        val path = if (params.isEmpty()) "/v1/log/$encoded" else "/v1/log/$encoded?" + params.joinToString("&")
        return getStream(path, readTimeoutMs = 15_000) { stream -> wireJson.decodeFromStream(stream) }
    }

    private fun <T> getStream(path: String, readTimeoutMs: Int, decode: (java.io.InputStream) -> T): T {
        val url = URI(endpoint.url + path).toURL()
        val conn = url.openConnection() as HttpURLConnection
        var okKeepAlive = false
        try {
            conn.requestMethod = "GET"
            conn.connectTimeout = 5_000
            conn.readTimeout = readTimeoutMs
            conn.useCaches = false
            conn.setRequestProperty("Authorization", "Bearer ${endpoint.token}")
            conn.setRequestProperty("Accept", "application/json")
            val status = conn.responseCode
            if (status !in 200..299) {
                val text = conn.errorStream?.use { it.readBytes().decodeToString() }.orEmpty()
                val message = runCatching {
                    wireJson.decodeFromString<Map<String, String>>(text)["error"]
                }.getOrNull()
                throw ApiError(status, message ?: "${endpoint.displayName} answered $status.")
            }
            val result = conn.inputStream.buffered().use(decode)
            okKeepAlive = true
            return result
        } catch (e: UnknownHostException) {
            throw Unreachable("Can't find ${url.host}.", e)
        } catch (e: ConnectException) {
            throw Unreachable("${endpoint.displayName} isn't answering.", e)
        } catch (e: NoRouteToHostException) {
            throw Unreachable("Can't reach ${endpoint.displayName}.", e)
        } catch (e: SocketTimeoutException) {
            throw Unreachable("${endpoint.displayName} timed out.", e)
        } finally {
            if (!okKeepAlive) conn.disconnect()
        }
    }
}

/** Returns paired peers ordered with [preferredUrl] first, preserving saved order for the rest. */
fun orderedPeers(peers: List<PeerEndpoint>, preferredUrl: String?): List<PeerEndpoint> {
    if (preferredUrl.isNullOrBlank()) return peers
    val pinned = peers.firstOrNull { it.url == preferredUrl } ?: return peers
    return listOf(pinned) + peers.filter { it.url != preferredUrl }
}
