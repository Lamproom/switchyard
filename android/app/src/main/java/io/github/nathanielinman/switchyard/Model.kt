package io.github.nathanielinman.switchyard

import android.app.Application
import android.os.SystemClock
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

data class LogSheetState(
    val id: String,
    val title: String,
    val run: Long? = null,
    val reply: LogReply? = null,
    val text: String = "",
    val follow: Boolean = true,
    val loading: Boolean = true,
    val error: String? = null,
)

data class RunStripState(
    val taskId: String,
    val label: String,
    val records: List<RunRecord> = emptyList(),
    val loading: Boolean = true,
    val error: String? = null,
)

data class UiState(
    val peers: List<PeerEndpoint> = emptyList(),
    val preferredUrl: String? = null,
    val activePeer: PeerEndpoint? = null,
    val offlinePeers: List<String> = emptyList(),
    val screen: Screen? = null,
    val tab: String = "live",
    val problem: String? = null,
    val proposed: PeerEndpoint? = null,
    val showPeersSheet: Boolean = false,
    val openTaskId: String? = null,
    val logSheet: LogSheetState? = null,
    val runStrip: RunStripState? = null,
    val history: HistoryData? = null,
    val historyRev: Long = -1,
    val historyLoading: Boolean = false,
    val historyError: String? = null,
    val watchedJobs: Map<String, WatchedMeta> = emptyMap(),
    val watchLine: Boolean = false,
    val generation: Int = 0,
)

/**
 * Multi-peer read-only viewer model. Follows the preferred paired hub first and
 * seamlessly fails over to any other paired hub that is awake, probing higher-
 * priority hubs back every 30 seconds.
 */
class Model(app: Application) : AndroidViewModel(app) {
    private val ctx = app.applicationContext
    private val _state = MutableStateFlow(
        UiState(
            peers = Store.peers(ctx),
            preferredUrl = Store.preferredUrl(ctx),
            watchedJobs = Store.watchedJobs(ctx),
            watchLine = Store.watchLine(ctx),
        ),
    )
    val state: StateFlow<UiState> = _state

    private var readAt = 0L
    private var serverNow = 0.0
    private var logPollJob: Job? = null

    suspend fun follow() = coroutineScope {
        launch { tick() }
        _state.map { Triple(it.peers, it.preferredUrl, it.generation) }
            .distinctUntilChanged()
            .collectLatest { (peers, preferred, _) ->
                if (peers.isNotEmpty()) {
                    followFleet(orderedPeers(peers, preferred))
                }
            }
    }

    private suspend fun followFleet(ordered: List<PeerEndpoint>) {
        var idx = 0
        var lastVersion: Long? = null
        var lastPreferredProbe = SystemClock.elapsedRealtime()
        val offline = linkedSetOf<String>()

        while (true) {
            // While on a fallback hub, probe the primary hub periodically so we return when it wakes.
            if (idx > 0 && SystemClock.elapsedRealtime() - lastPreferredProbe >= 30_000) {
                lastPreferredProbe = SystemClock.elapsedRealtime()
                val primary = ordered.first()
                val ok = runCatching { withContext(Dispatchers.IO) { Api(primary).hello() } }.isSuccess
                if (ok) {
                    offline.remove(primary.displayName)
                    idx = 0
                    lastVersion = null
                    continue
                }
            }
            val endpoint = ordered[idx]
            try {
                val screen = withContext(Dispatchers.IO) { Api(endpoint).screen(after = lastVersion) }
                if (screen.wire > WIRE) {
                    _state.update {
                        it.copy(problem = "${endpoint.displayName} speaks a newer wire version (${screen.wire}). Update this app.")
                    }
                    delay(10_000)
                    continue
                }
                offline.remove(endpoint.displayName)
                val changed = screen.version != lastVersion || _state.value.activePeer?.url != endpoint.url
                lastVersion = screen.version
                if (changed) {
                    readAt = SystemClock.elapsedRealtime()
                    serverNow = screen.now
                    _state.update { st ->
                        st.copy(
                            activePeer = endpoint,
                            offlinePeers = offline.toList(),
                            screen = screen,
                            problem = null,
                        )
                    }
                    if (_state.value.tab == "history" && screen.historyRev != _state.value.historyRev) {
                        loadHistory()
                    }
                    val finished = detectFinishedJobs(_state.value.watchedJobs, screen)
                    if (finished.isNotEmpty()) {
                        finished.forEach { ev ->
                            if (Store.claimFinishedWatch(ctx, ev.id)) {
                                Notices.jobFinished(ctx, ev)
                            }
                        }
                        _state.update { it.copy(watchedJobs = Store.watchedJobs(ctx)) }
                        RunWatchService.sync(ctx)
                    }
                } else {
                    _state.update { it.copy(activePeer = endpoint, offlinePeers = offline.toList(), problem = null) }
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: ApiError) {
                if (e.status == 401) {
                    offline += "${endpoint.displayName} (re-pair)"
                } else {
                    offline += endpoint.displayName
                }
                if (ordered.size > 1) {
                    idx = (idx + 1) % ordered.size
                    lastVersion = null
                    _state.update { it.copy(offlinePeers = offline.toList(), problem = e.message) }
                    delay(1_000)
                } else {
                    _state.update { it.copy(offlinePeers = offline.toList(), problem = e.message ?: "Hub refused connection.") }
                    delay(8_000)
                }
            } catch (e: Exception) {
                offline += endpoint.displayName
                if (ordered.size > 1) {
                    idx = (idx + 1) % ordered.size
                    lastVersion = null
                    _state.update {
                        it.copy(
                            offlinePeers = offline.toList(),
                            problem = if (_state.value.screen == null) "Trying next hub…" else null,
                        )
                    }
                    delay(1_000)
                } else {
                    _state.update { it.copy(offlinePeers = offline.toList(), problem = e.message ?: "Can't reach hub.") }
                    delay(5_000)
                }
            }
        }
    }

    private suspend fun tick() {
        while (true) {
            val active = _state.value.screen?.let { it.headline.active > 0 || it.headline.queued > 0 } == true
            delay(if (active) 1_000 else 30_000)
            if (readAt == 0L) continue
            val now = serverNow + (SystemClock.elapsedRealtime() - readAt) / 1000.0
            _state.update { st ->
                val s = st.screen ?: return@update st
                st.copy(screen = s.copy(now = now))
            }
        }
    }

    fun tab(id: String) {
        _state.update { it.copy(tab = id) }
        if (id == "history") {
            val rev = _state.value.screen?.historyRev ?: -1
            if (_state.value.history == null || _state.value.historyRev != rev) {
                loadHistory()
            }
        }
    }

    fun loadHistory() {
        val ep = _state.value.activePeer ?: return
        val rev = _state.value.screen?.historyRev ?: -1
        _state.update { it.copy(historyLoading = true, historyError = null) }
        viewModelScope.launch {
            runCatching { withContext(Dispatchers.IO) { Api(ep).history(limit = 150) } }
                .onSuccess { h ->
                    _state.update { it.copy(history = h, historyRev = rev, historyLoading = false, historyError = null) }
                }
                .onFailure { e ->
                    if (e is CancellationException) throw e
                    _state.update { it.copy(historyLoading = false, historyError = e.message ?: "Could not load history.") }
                }
        }
    }

    fun openTask(id: String?) {
        _state.update { it.copy(openTaskId = id) }
    }

    fun openRunStrip(taskId: String, label: String) {
        val ep = _state.value.activePeer ?: return
        _state.update { it.copy(runStrip = RunStripState(taskId, label, loading = true)) }
        viewModelScope.launch {
            runCatching { withContext(Dispatchers.IO) { Api(ep).history(task = taskId, limit = 40) } }
                .onSuccess { h ->
                    _state.update { st ->
                        if (st.runStrip?.taskId != taskId) st else st.copy(
                            runStrip = RunStripState(taskId, label, records = h.records.sortedByDescending { it.ended }, loading = false),
                        )
                    }
                }
                .onFailure { e ->
                    if (e is CancellationException) throw e
                    _state.update { st ->
                        if (st.runStrip?.taskId != taskId) st else st.copy(
                            runStrip = RunStripState(taskId, label, loading = false, error = e.message ?: "Failed to load runs."),
                        )
                    }
                }
        }
    }

    fun closeRunStrip() = _state.update { it.copy(runStrip = null) }

    fun openLog(id: String, title: String? = null, run: Long? = null) {
        val resolvedTitle = title ?: _state.value.screen?.task(id)?.label ?: id
        val followDefault = run == null && (_state.value.screen?.task(id)?.active == true)
        _state.update {
            it.copy(
                logSheet = LogSheetState(id = id, title = resolvedTitle, run = run, follow = followDefault, loading = true),
            )
        }
        startLogPolling(id, run)
    }

    fun closeLog() {
        logPollJob?.cancel()
        logPollJob = null
        _state.update { it.copy(logSheet = null) }
    }

    fun toggleLogFollow() {
        _state.update { st ->
            val l = st.logSheet ?: return@update st
            st.copy(logSheet = l.copy(follow = !l.follow))
        }
    }

    private fun startLogPolling(id: String, run: Long?) {
        logPollJob?.cancel()
        logPollJob = viewModelScope.launch {
            var offset: Long? = null
            var buffer = ""
            while (true) {
                val sheet = _state.value.logSheet ?: return@launch
                if (sheet.id != id || sheet.run != run) return@launch
                val ep = _state.value.activePeer ?: return@launch
                try {
                    val reply = withContext(Dispatchers.IO) { Api(ep).log(id, run, offset) }
                    if (offset == null || reply.from != offset) {
                        buffer = reply.text
                    } else if (reply.text.isNotEmpty()) {
                        buffer += reply.text
                    }
                    offset = reply.end
                    _state.update { st ->
                        val cur = st.logSheet ?: return@update st
                        if (cur.id != id || cur.run != run) return@update st
                        st.copy(logSheet = cur.copy(reply = reply, text = buffer, loading = false, error = null))
                    }
                    val keepFollowing = _state.value.logSheet?.follow == true && run == null && reply.active
                    if (!keepFollowing) {
                        delay(2_500)
                        if (_state.value.logSheet?.follow != true || run != null) return@launch
                    } else {
                        delay(1_500)
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    _state.update { st ->
                        val cur = st.logSheet ?: return@update st
                        st.copy(logSheet = cur.copy(loading = false, error = e.message ?: "Log unavailable."))
                    }
                    return@launch
                }
            }
        }
    }

    fun toggleWatchJob(id: String, label: String) {
        val current = _state.value.watchedJobs.toMutableMap()
        if (current.containsKey(id)) {
            current.remove(id)
        } else {
            val now = _state.value.screen?.now ?: (System.currentTimeMillis() / 1000.0)
            current[id] = WatchedMeta(id = id, label = label, since = now)
        }
        Store.setWatchedJobs(ctx, current)
        _state.update { it.copy(watchedJobs = current) }
        RunWatchService.sync(ctx)
    }

    fun toggleWatchLine() {
        val next = !_state.value.watchLine
        Store.setWatchLine(ctx, next)
        _state.update { it.copy(watchLine = next) }
        RunWatchService.sync(ctx)
    }

    fun showPeers(show: Boolean) = _state.update { it.copy(showPeersSheet = show) }

    fun setPreferredPeer(url: String?) {
        Store.setPreferredUrl(ctx, url)
        _state.update { it.copy(preferredUrl = url, generation = it.generation + 1) }
    }

    fun removePeer(url: String) {
        val next = Store.removePeer(ctx, url)
        val pref = Store.preferredUrl(ctx)
        _state.update {
            it.copy(
                peers = next,
                preferredUrl = pref,
                activePeer = if (it.activePeer?.url == url) null else it.activePeer,
                screen = if (next.isEmpty()) null else it.screen,
                generation = it.generation + 1,
            )
        }
    }

    fun propose(link: String) {
        val endpoint = PeerEndpoint.parse(link) ?: run {
            _state.update { it.copy(problem = "That is not a switchyard pair link.") }
            return
        }
        _state.update { it.copy(proposed = endpoint) }
    }

    fun dismissProposal() = _state.update { it.copy(proposed = null) }

    fun pair(link: String, done: (String?) -> Unit) {
        val endpoint = PeerEndpoint.parse(link) ?: return done("That is not a switchyard pair link.")
        pair(endpoint, done)
    }

    fun pair(endpoint: PeerEndpoint, done: (String?) -> Unit) {
        viewModelScope.launch {
            val res = runCatching { withContext(Dispatchers.IO) { Api(endpoint).hello() } }
            res.onSuccess { hello ->
                val resolved = if (endpoint.name.isBlank() && hello.machine.isNotBlank()) {
                    endpoint.copy(name = hello.machine)
                } else {
                    endpoint
                }
                val updated = Store.upsertPeer(ctx, resolved)
                _state.update { st ->
                    st.copy(
                        peers = updated,
                        proposed = null,
                        showPeersSheet = false,
                        problem = null,
                        generation = st.generation + 1,
                    )
                }
                Watch.schedule(ctx)
                Watch.now(ctx)
                done(null)
            }.onFailure { e ->
                if (e is CancellationException) throw e
                done(e.message ?: "The hub did not answer.")
            }
        }
    }

    fun refreshStateFromPrefs() {
        _state.update {
            it.copy(
                watchedJobs = Store.watchedJobs(ctx),
                watchLine = Store.watchLine(ctx),
            )
        }
    }
}
