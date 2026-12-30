package io.github.nathanielinman.switchyard

import androidx.compose.runtime.Immutable
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

/** Wire format version spoken by `yard serve`. */
const val WIRE = 1

val wireJson = Json {
    ignoreUnknownKeys = true
    coerceInputValues = true
    isLenient = true
}

@Serializable
data class Hello(
    val wire: Int = 1,
    val version: Long = 0,
    val machine: String = "",
    @SerialName("read_only") val readOnly: Boolean = false,
    @SerialName("daemon_ok") val daemonOk: Boolean = true,
)

@Immutable
@Serializable
data class WirePalette(
    val panel: String = "#1e2024",
    val well: String = "#17191c",
    val tile: String = "#26292e",
    @SerialName("tile_hover") val tileHover: String = "#2f3339",
    val border: String = "#363b43",
    val fg: String = "#c5c8c6",
    val bright: String = "#eceff4",
    val dim: String = "#7c838e",
    val accent: String = "#88c0d0",
    val ok: String = "#a3be8c",
    val warn: String = "#ebcb8b",
    val burn: String = "#d08770",
    val bad: String = "#bf616a",
    val violet: String = "#b48ead",
    val frost: String = "#8fbcbb",
    val blue: String = "#81a1c1",
)

@Immutable
@Serializable
data class LampLine(
    val state: String = "idle",
    val count: Int = 0,
    val tooltip: String = "",
)

@Immutable
@Serializable
data class HeadlineLine(
    val active: Int = 0,
    val queued: Int = 0,
    @SerialName("clears_in") val clearsIn: Double = 0.0,
    val guessed: Int = 0,
    val summary: String = "",
    val stats: String = "",
    @SerialName("idle_summary") val idleSummary: String = "",
    @SerialName("mem_used") val memUsed: Long? = null,
    @SerialName("mem_cap") val memCap: Long = 0,
    @SerialName("mem_available") val memAvailable: Long = 0,
    @SerialName("mem_total") val memTotal: Long = 0,
    @SerialName("waiting_memory") val waitingMemory: Boolean = false,
)

@Immutable
@Serializable
data class DownLine(
    val reason: String = "",
    @SerialName("for_secs") val forSecs: Double = 0.0,
    @SerialName("retry_in") val retryIn: Double? = null,
    @SerialName("when") val whenText: String = "",
)

@Immutable
@Serializable
data class FailureLine(
    val id: String = "",
    val ago: Double = 0.0,
    val detail: String = "",
)

@Immutable
@Serializable
data class DepotJobLine(
    val id: String = "",
    val what: String = "",
    val from: String = "",
    val right: String = "",
    val progress: Double? = null,
    val waiting: Boolean = false,
    val long: Boolean = false,
    val detail: String = "",
    val step: String? = null,
    val since: Double? = null,
    val usual: Double? = null,
    @SerialName("mem_used") val memUsed: Long? = null,
    @SerialName("mem_peak") val memPeak: Long? = null,
    @SerialName("mem_cap") val memCap: Long? = null,
    val cores: Double? = null,
)

@Immutable
@Serializable
data class DepotLine(
    val name: String = "",
    val here: Boolean = false,
    val lamp: String = "idle",
    val full: Boolean = false,
    val checking: Boolean = false,
    val word: String? = null,
    val load: Double = 0.0,
    val cores: Double? = null,
    @SerialName("cores_used") val coresUsed: Double = 0.0,
    val mem: Long? = null,
    @SerialName("mem_used") val memUsed: Long = 0,
    @SerialName("mem_asked") val memAsked: Long = 0,
    @SerialName("max_jobs") val maxJobs: Int = 0,
    val down: DownLine? = null,
    val jobs: List<DepotJobLine> = emptyList(),
    val more: Int = 0,
    val ticks: List<String> = emptyList(),
    val runs: Int = 0,
    val failed: FailureLine? = null,
    val foot: String = "",
    @SerialName("foot_bad") val footBad: Boolean = false,
)

@Immutable
@Serializable
data class CarLine(
    val id: String = "",
    val what: String = "",
    val from: String = "",
    val subtitle: String = "",
    val place: Int? = null,
    val waited: Double = 0.0,
    val running: Double? = null,
    val usual: Double? = null,
    val eta: Double = 0.0,
    val progress: Double? = null,
    val step: String? = null,
    @SerialName("long_wait") val longWait: Boolean = false,
    val left: String = "",
    val right: String = "",
    val detail: String = "",
    val since: Double? = null,
    @SerialName("mem_used") val memUsed: Long? = null,
)

@Immutable
@Serializable
data class StrandedLine(
    val id: String = "",
    val what: String = "",
    val from: String = "",
    val waited: Double = 0.0,
    val waiting: String = "",
    val why: String = "",
    val detail: String = "",
)

@Immutable
@Serializable
data class BarLine(
    val id: String = "",
    val label: String = "",
    val what: String = "",
    val from: String = "",
    val asked: Double = 0.0,
    val start: Double = 0.0,
    val end: Double = 0.0,
    val kind: String = "ok",
    val line: Int = 0,
    val guessed: Boolean = false,
    val detail: String = "",
)

@Immutable
@Serializable
data class TrackLine(
    val name: String = "",
    val here: Boolean = false,
    val lamp: String = "idle",
    val word: String? = null,
    @SerialName("word_bad") val wordBad: Boolean = false,
    val lines: Int = 1,
    val bars: List<BarLine> = emptyList(),
    val downs: List<List<Double>> = emptyList(),
    @SerialName("down_note") val downNote: String = "",
)

@Immutable
@Serializable
data class TickLine(
    val at: Double = 0.0,
    val label: String = "",
)

@Immutable
@Serializable
data class LineRun(
    val task: String = "",
    val label: String = "",
    val place: String? = null,
    val asked: Double = 0.0,
    val started: Double = 0.0,
    val ended: Double = 0.0,
    val outcome: String = "ok",
    val code: Int = 0,
    val error: String? = null,
)

@Immutable
@Serializable
data class NeedLine(
    val id: String = "",
    val kind: String = "failed",
    val mark: String = "✕",
    val label: String = "",
    val why: String = "",
)

@Immutable
@Serializable
data class ComingLine(
    val id: String = "",
    val label: String = "",
    val machine: String? = null,
    @SerialName("next_run") val nextRun: Double = 0.0,
    @SerialName("next_label") val nextLabel: String = "",
    val schedule: String? = null,
)

@Immutable
@Serializable
data class ChipLine(
    val name: String = "",
    val kind: String = "tags",
    val configured: Boolean = false,
    val count: Int = 0,
    val failed: Int = 0,
    val unreachable: Double? = null,
)

@Immutable
@Serializable
data class StepInfo(
    val index: Int = 0,
    val total: Int = 0,
    val name: String = "",
    val attempt: Int = 1,
)

@Immutable
@Serializable
data class LastRun(
    val outcome: String = "ok",
    val at: Double = 0.0,
    val duration: Double = 0.0,
    val message: String? = null,
)

@Immutable
@Serializable
data class TargetLine(
    val name: String = "",
    val state: String = "unknown",
    val chip: String = "",
    val commit: String = "",
    val behind: Int? = null,
    val at: Double? = null,
    val failed: String? = null,
    val detail: String = "",
)

@Immutable
@Serializable
data class TaskLine(
    val id: String = "",
    val label: String = "",
    val subtitle: String = "",
    val description: String = "",
    val machine: String? = null,
    val place: String? = null,
    val tags: List<String> = emptyList(),
    val chips: List<String> = emptyList(),
    val phase: String = "idle",
    val since: Double = 0.0,
    @SerialName("status_line") val statusLine: String = "",
    val step: StepInfo? = null,
    val typical: Double? = null,
    val mem: Long? = null,
    val cpu: Double? = null,
    val last: LastRun? = null,
    @SerialName("next_run") val nextRun: Double? = null,
    @SerialName("next_label") val nextLabel: String? = null,
    val overdue: Boolean = false,
    val approval: Boolean = false,
    val target: TargetLine? = null,
    val watched: Boolean = false,
    val shelf: Boolean = false,
    val stale: Boolean = false,
    val unreachable: Double? = null,
    @SerialName("error_text") val errorText: String? = null,
    @SerialName("error_loc") val errorLoc: String? = null,
    @SerialName("is_exec") val isExec: Boolean = false,
    val active: Boolean = false,
)

@Immutable
@Serializable
data class ProbeLine(
    val id: String = "",
    val label: String = "",
    val kind: String = "",
    val target: String = "",
    val status: String = "unknown",
    val since: Double = 0.0,
    val line: String = "",
    val reason: String = "",
    val ms: Double? = null,
    val after: String? = null,
    val fails: Int = 0,
    @SerialName("fails_down") val failsDown: Int = 0,
)

@Immutable
@Serializable
data class MonitorGroupLine(
    val machine: String = "",
    val peer: Boolean = false,
    val unreachable: Double? = null,
    @SerialName("link_words") val linkWords: String = "",
    val probes: List<ProbeLine> = emptyList(),
)

@Immutable
@Serializable
data class HostBattery(
    val percent: Int = 0,
    val charging: Boolean = false,
)

@Immutable
@Serializable
data class MachineLine(
    val name: String = "",
    val here: Boolean = false,
    val state: String = "up",
    val since: Double = 0.0,
    @SerialName("link_words") val linkWords: String = "",
    val reason: String = "",
    val lamp: String = "green",
    @SerialName("tasks_count") val tasksCount: Int = 0,
    @SerialName("failing_count") val failingCount: Int = 0,
    @SerialName("running_count") val runningCount: Int = 0,
    @SerialName("probes_up") val probesUp: Int = 0,
    @SerialName("probes_down") val probesDown: Int = 0,
    @SerialName("probes_held") val probesHeld: Int = 0,
    @SerialName("health_level") val healthLevel: String? = null,
    @SerialName("health_reasons") val healthReasons: List<String> = emptyList(),
    val battery: HostBattery? = null,
)

@Immutable
@Serializable
data class ProblemLine(
    val file: String = "",
    val message: String = "",
)

@Immutable
@Serializable
data class Screen(
    val wire: Int = 1,
    val version: Long = 0,
    /** The hub's daemon does not answer: the rest is how things stood before. */
    val away: Boolean = false,
    @SerialName("read_only") val readOnly: Boolean = false,
    val now: Double = 0.0,
    val machine: String = "",
    val lamp: LampLine = LampLine(),
    val headline: HeadlineLine = HeadlineLine(),
    val depots: List<DepotLine> = emptyList(),
    val cars: List<CarLine> = emptyList(),
    val stranded: List<StrandedLine> = emptyList(),
    val tracks: List<TrackLine> = emptyList(),
    val span: List<Double> = listOf(-60.0, 60.0),
    val ticks: List<TickLine> = emptyList(),
    val notices: List<String> = emptyList(),
    val recent: List<LineRun> = emptyList(),
    val needs: List<NeedLine> = emptyList(),
    val coming: List<ComingLine> = emptyList(),
    val chips: List<ChipLine> = emptyList(),
    val tasks: List<TaskLine> = emptyList(),
    val monitors: List<MonitorGroupLine> = emptyList(),
    val machines: List<MachineLine> = emptyList(),
    val problems: List<ProblemLine> = emptyList(),
    @SerialName("history_rev") val historyRev: Long = 0,
    @SerialName("inspection_configured") val inspectionConfigured: Boolean = false,
    val palette: WirePalette = WirePalette(),
) {
    private val taskById: Map<String, TaskLine> by lazy(LazyThreadSafetyMode.PUBLICATION) {
        tasks.associateBy { it.id }
    }

    fun task(id: String): TaskLine? = taskById[id]
    fun activeJobsCount(): Int = headline.active
}

@Serializable
data class GlanceJob(
    val id: String = "",
    val label: String = "",
    val from: String = "",
    val place: String? = null,
    val step: String? = null,
    val since: Double? = null,
    val usual: Double? = null,
    val progress: Double? = null,
)

@Serializable
data class GlanceProbe(
    val machine: String = "",
    val id: String = "",
    val label: String = "",
    val status: String = "",
    val reason: String = "",
)

@Serializable
data class GlancePeer(
    val name: String = "",
    val since: Double = 0.0,
    val reason: String = "",
)

@Serializable
data class Glance(
    val wire: Int = 1,
    val version: Long = 0,
    val away: Boolean = false,
    val now: Double = 0.0,
    val machine: String = "",
    val lamp: LampLine = LampLine(),
    @SerialName("active_count") val activeCount: Int = 0,
    @SerialName("queued_count") val queuedCount: Int = 0,
    @SerialName("clears_in") val clearsIn: Double = 0.0,
    val summary: String = "",
    val active: List<GlanceJob> = emptyList(),
    val needs: List<NeedLine> = emptyList(),
    @SerialName("probes_down") val probesDown: List<GlanceProbe> = emptyList(),
    @SerialName("peers_down") val peersDown: List<GlancePeer> = emptyList(),
)

@Immutable
@Serializable
data class StepTime(
    val name: String = "",
    val secs: Double = 0.0,
    val attempts: Int = 1,
)

@Immutable
@Serializable
data class GitRef(
    val sha: String = "",
    val branch: String = "",
    val dirty: Int = 0,
)

@Immutable
@Serializable
data class ErrorHit(
    val index: Int = 0,
    val text: String = "",
    val file: String? = null,
    val line: Int? = null,
    val col: Int? = null,
    val matcher: String = "",
)

@Immutable
@Serializable
data class RunRecord(
    val run: Long = 0,
    val task: String = "",
    val label: String = "",
    val requested: Double = 0.0,
    val started: Double = 0.0,
    val ended: Double = 0.0,
    val outcome: String = "ok",
    val code: Int = 0,
    val message: String? = null,
    val error: ErrorHit? = null,
    val steps: List<StepTime> = emptyList(),
    @SerialName("queued_secs") val queuedSecs: Double = 0.0,
    @SerialName("build_secs") val buildSecs: Double = 0.0,
    @SerialName("run_secs") val runSecs: Double = 0.0,
    @SerialName("peak_mem") val peakMem: Long? = null,
    @SerialName("mem_cap") val memCap: Long? = null,
    @SerialName("mem_from") val memFrom: String? = null,
    val params: Map<String, String> = emptyMap(),
    val variant: String? = null,
    val git: GitRef? = null,
    val log: String? = null,
    val trigger: String = "manual",
    val place: String? = null,
    @SerialName("failed_tests") val failedTests: List<String> = emptyList(),
)

@Immutable
@Serializable
data class Episode(
    val task: String = "",
    val who: String = "",
    val lamp: String = "Go",
    val what: String = "",
    val sub: String = "",
    val chip: List<String>? = null,
    @SerialName("when") val whenText: String = "",
    val marks: List<String> = emptyList(),
    val detail: String = "",
    val runs: List<Long> = emptyList(),
    val ended: Double = 0.0,
)

@Immutable
@Serializable
data class Day(
    val label: String = "",
    val episodes: List<Episode> = emptyList(),
)

@Immutable
@Serializable
data class HistoryData(
    val offset: Long = 0,
    val records: List<RunRecord> = emptyList(),
    val days: List<Day> = emptyList(),
    val week: HistoryWeekRaw = HistoryWeekRaw(),
)

@Immutable
@Serializable
data class HistoryWeekRaw(
    @SerialName("building_secs") val buildingSecs: Double = 0.0,
    @SerialName("waiting_secs") val waitingSecs: Double = 0.0,
    val runs: Int = 0,
    val failures: Int = 0,
    val flakiest: kotlinx.serialization.json.JsonArray? = null,
    val slower: kotlinx.serialization.json.JsonArray? = null,
) {
    fun flakiestLabel(): String? {
        val arr = flakiest ?: return null
        if (arr.size < 2) return null
        return "${arr[0].toString().trim('"')} (${arr[1]})"
    }

    fun slowerLabel(): String? {
        val arr = slower ?: return null
        if (arr.size < 2) return null
        val pct = arr[1].toString().toDoubleOrNull()?.let { Math.round(it * 100) } ?: return null
        return "${arr[0].toString().trim('"')} (+${pct}%)"
    }
}

@Immutable
@Serializable
data class LogReply(
    val id: String = "",
    val run: Long? = null,
    val from: Long = 0,
    val end: Long = 0,
    /** Which run's log it is: another number than before starts it over. */
    val head: Long = 0,
    val text: String = "",
    @SerialName("error_line") val errorLine: Int? = null,
    @SerialName("error_text") val errorText: String? = null,
    val phase: String = "idle",
    val active: Boolean = false,
)
