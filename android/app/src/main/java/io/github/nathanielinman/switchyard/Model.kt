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
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

data class LogSheetState(
    val id: String,
    val title: String,
    val run: Long? = null,
    /** The hub it is read from, whichever the app follows by now. */
    val hub: String? = null,
    val reply: LogReply? = null,
    val text: String = "",
    val lines: List<String> = emptyList(),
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

    private val _clockNow = MutableStateFlow(0.0)
    val clockNow: StateFlow<Double> = _clockNow

    private var readAt = 0L
    private var serverNow = 0.0
    private var logPollJob: Job? = null

    /** The app is on the screen: only then is an open log asked for. */
    private val shown = MutableStateFlow(false)

    suspend fun follow(): Unit = coroutineScope {
        shown.value = true
        launch { tick() }
        var lastAppliedVersion: Long? = null
        var lastAppliedPeerUrl: String? = null
        val lease = FleetFeed.retain(ctx)
        try {
            FleetFeed.updates.collect { snap ->
                val screen = snap.screen
                if (
                    screen != null && (
                        screen.version != lastAppliedVersion ||
                            snap.activePeer?.url != lastAppliedPeerUrl ||
                            _state.value.screen == null
                        )
                ) {
                    lastAppliedVersion = screen.version
                    lastAppliedPeerUrl = snap.activePeer?.url
                    readAt = snap.receivedAtMs
                    serverNow = screen.now
                    _clockNow.value = if (snap.receivedAtMs > 0L) {
                        screen.now + (SystemClock.elapsedRealtime() - snap.receivedAtMs) / 1000.0
                    } else {
                        screen.now
                    }
                    val storedWatched = Store.watchedJobs(ctx)
                    val storedWatchLine = Store.watchLine(ctx)
                    _state.update { st ->
                        st.copy(
                            activePeer = snap.activePeer,
                            offlinePeers = snap.offlinePeers,
                            screen = screen,
                            problem = snap.problem,
                            watchedJobs = if (storedWatched != st.watchedJobs) storedWatched else st.watchedJobs,
                            watchLine = if (storedWatchLine != st.watchLine) storedWatchLine else st.watchLine,
                        )
                    }
                    if (_state.value.tab == "history" && screen.historyRev != _state.value.historyRev) {
                        loadHistory()
                    }
                    Store.markStarted(ctx, startedJobs(_state.value.watchedJobs, screen, snap.activePeer?.url))
                    val finished = detectFinishedJobs(_state.value.watchedJobs, screen, snap.activePeer?.url)
                    if (finished.isNotEmpty()) {
                        finished.forEach { ev ->
                            if (Store.claimFinishedWatch(ctx, ev.key)) {
                                Notices.jobFinished(ctx, ev)
                            }
                        }
                        _state.update { it.copy(watchedJobs = Store.watchedJobs(ctx)) }
                        RunWatchService.sync(ctx)
                    }
                } else if (
                    _state.value.activePeer?.url != snap.activePeer?.url ||
                    _state.value.offlinePeers != snap.offlinePeers ||
                    _state.value.problem != snap.problem ||
                    (screen == null && _state.value.screen != null && _state.value.peers.isEmpty())
                ) {
                    _state.update { st ->
                        st.copy(
                            activePeer = snap.activePeer,
                            offlinePeers = snap.offlinePeers,
                            problem = snap.problem,
                            screen = if (screen == null && st.peers.isEmpty()) null else st.screen,
                        )
                    }
                }
            }
        } finally {
            shown.value = false
            lease.close()
        }
    }

    private suspend fun tick() {
        _state
            .map { it.screen?.let { s -> s.headline.active > 0 || s.headline.queued > 0 } == true }
            .distinctUntilChanged()
            .collectLatest { active ->
                while (true) {
                    if (readAt > 0L) {
                        _clockNow.value = serverNow + (SystemClock.elapsedRealtime() - readAt) / 1000.0
                    }
                    delay(if (active) 1_000 else 30_000)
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

    fun openLog(id: String, title: String? = null, run: Long? = null, hub: String? = null) {
        val resolvedTitle = title ?: _state.value.screen?.task(id)?.label ?: id
        val followDefault = run == null && (_state.value.screen?.task(id)?.active == true)
        _state.update {
            val from = hub?.takeIf { url -> Store.peers(ctx).any { p -> p.url == url } } ?: it.activePeer?.url
            it.copy(
                logSheet = LogSheetState(id = id, title = resolvedTitle, run = run, hub = from, follow = followDefault, loading = true),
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
        // The poller ends by itself once nothing is followed.
        val l = _state.value.logSheet ?: return
        if (l.follow && logPollJob?.isActive != true) startLogPolling(l.id, l.run)
    }

    private data class LogDelta(
        val lines: List<String>?,
        val drop: Int,
        val reset: Boolean,
        val base: Int,
    )

    private fun startLogPolling(id: String, run: Long?) {
        logPollJob?.cancel()
        logPollJob = viewModelScope.launch {
            var offset: Long? = null
            var head = 0L
            var lines = ArrayList<String>()
            var trailing = ""
            var errLine: Int? = null
            var errText: String? = null
            val maxLines = 4_000
            while (true) {
                shown.first { it }
                val sheet = _state.value.logSheet ?: return@launch
                if (sheet.id != id || sheet.run != run) return@launch
                // Opened from a notice, the log is asked for before a hub has answered.
                val ep = Store.peers(ctx).firstOrNull { it.url == sheet.hub } ?: _state.mapNotNull { it.activePeer }.first()
                try {
                    var reply = withContext(Dispatchers.IO) { Api(ep).log(id, run, offset) }
                    if (offset != null && head != 0L && reply.head != 0L && reply.head != head) {
                        // A new run's log, already past where the old one ended: all of it.
                        offset = null
                        reply = withContext(Dispatchers.IO) { Api(ep).log(id, run, null) }
                    }
                    head = reply.head
                    val delta = withContext(Dispatchers.Default) {
                        var changed = false
                        var drop = 0
                        var reset = false
                        val prevBase = lines.size
                        if (offset == null || reply.from != offset) {
                            reset = true
                            lines = ArrayList()
                            trailing = ""
                            if (reply.text.isNotEmpty()) {
                                val parts = reply.text.trimEnd('\n').split('\n')
                                drop = (parts.size - maxLines).coerceAtLeast(0)
                                lines.addAll(if (drop > 0) parts.subList(drop, parts.size) else parts)
                                trailing = if (reply.text.endsWith('\n')) "" else parts.lastOrNull().orEmpty()
                                if (trailing.isNotEmpty() && lines.isNotEmpty()) {
                                    lines.removeAt(lines.lastIndex)
                                }
                            }
                            changed = true
                        } else if (reply.text.isNotEmpty()) {
                            val combined = trailing + reply.text
                            val endsNl = combined.endsWith('\n')
                            val parts = (if (endsNl) combined.dropLast(1) else combined).split('\n')
                            if (endsNl) {
                                lines.addAll(parts)
                                trailing = ""
                            } else if (parts.isNotEmpty()) {
                                lines.addAll(parts.subList(0, parts.lastIndex))
                                trailing = parts.last()
                            }
                            if (lines.size > maxLines) {
                                drop = lines.size - maxLines
                                lines.subList(0, drop).clear()
                            }
                            changed = true
                        }
                        val next = if (!changed) null else {
                            if (trailing.isEmpty()) lines.toList() else ArrayList<String>(lines.size + 1).apply {
                                addAll(lines)
                                add(trailing)
                            }
                        }
                        LogDelta(next, drop, reset, prevBase)
                    }
                    if (delta.reset) {
                        errLine = reply.errorLine?.let { (it - delta.drop).takeIf { i -> i >= 0 } }
                        errText = reply.errorText
                    } else if (delta.lines != null) {
                        errLine = errLine?.let { (it - delta.drop).takeIf { i -> i >= 0 } }
                        if (reply.errorLine != null) {
                            errLine = (delta.base + reply.errorLine - delta.drop).takeIf { it >= 0 }
                        }
                        if (!reply.errorText.isNullOrBlank()) {
                            errText = reply.errorText
                        }
                    } else if (!reply.errorText.isNullOrBlank()) {
                        errText = reply.errorText
                    }
                    val adjustedReply = reply.copy(errorLine = errLine, errorText = errText)
                    offset = reply.end
                    _state.update { st ->
                        val cur = st.logSheet ?: return@update st
                        if (cur.id != id || cur.run != run) return@update st
                        val nextLines = delta.lines ?: cur.lines
                        st.copy(logSheet = cur.copy(reply = adjustedReply, lines = nextLines, loading = false, error = null))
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
                    val following = _state.value.logSheet?.follow == true && run == null
                    _state.update { st ->
                        val cur = st.logSheet ?: return@update st
                        if (cur.id != id || cur.run != run) return@update st
                        st.copy(logSheet = cur.copy(loading = false, error = e.message ?: "Log unavailable."))
                    }
                    if (!following) return@launch
                    delay(4_000)
                }
            }
        }
    }

    fun toggleWatchJob(id: String, label: String) {
        val st = _state.value
        val log = st.logSheet?.takeIf { it.id == id }
        val hub = log?.hub ?: st.activePeer?.url
        val watch = st.watchedJobs.onHub(hub)[id]
        if (watch != null) {
            Store.claimFinishedWatch(ctx, watch.key)
        } else {
            // The screen is of the hub that is followed, a log may be of another.
            val screen = st.screen?.takeIf { hub == st.activePeer?.url }
            val now = screen?.now ?: (System.currentTimeMillis() / 1000.0)
            val phase = if (screen != null) screen.task(id)?.phase else log?.reply?.phase
            Store.addWatch(ctx, WatchedMeta(id, label, since = now, peerUrl = hub, started = phase != "queued" && phase != "waiting"))
        }
        _state.update { it.copy(watchedJobs = Store.watchedJobs(ctx)) }
        RunWatchService.sync(ctx)
    }

    fun toggleWatchLine() {
        val next = !_state.value.watchLine
        Store.setWatchLine(ctx, next, _state.value.activePeer?.url)
        _state.update { it.copy(watchLine = next) }
        RunWatchService.sync(ctx)
    }

    fun showPeers(show: Boolean) = _state.update { it.copy(showPeersSheet = show) }

    fun setPreferredPeer(url: String?) {
        Store.setPreferredUrl(ctx, url)
        _state.update { it.copy(preferredUrl = url, generation = it.generation + 1) }
        FleetFeed.restart(ctx)
    }

    fun removePeer(url: String) {
        val next = Store.removePeer(ctx, url)
        val pref = Store.preferredUrl(ctx)
        // Nobody is left to say how what was watched there ends.
        Store.dropWatchesOf(ctx, url)
        if (Store.watchLineHub(ctx) == url) Store.setWatchLine(ctx, false)
        _state.update {
            it.copy(
                watchedJobs = Store.watchedJobs(ctx),
                watchLine = Store.watchLine(ctx),
                peers = next,
                preferredUrl = pref,
                activePeer = if (it.activePeer?.url == url) null else it.activePeer,
                screen = if (next.isEmpty()) null else it.screen,
                generation = it.generation + 1,
            )
        }
        RunWatchService.sync(ctx)
        FleetFeed.restart(ctx)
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
                FleetFeed.restart(ctx)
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
