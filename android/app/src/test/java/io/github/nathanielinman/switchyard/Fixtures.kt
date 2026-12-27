package io.github.nathanielinman.switchyard

object Fixtures {
    private fun load(name: String): String =
        checkNotNull(Fixtures::class.java.getResourceAsStream("/demo/$name")) { "missing demo fixture: $name" }
            .bufferedReader()
            .use { it.readText() }

    val screen: Screen by lazy { wireJson.decodeFromString(load("screen.json")) }
    val glance: Glance by lazy { wireJson.decodeFromString(load("glance.json")) }
    val history: HistoryData by lazy { wireJson.decodeFromString(load("history.json")) }
    val log: LogReply by lazy { wireJson.decodeFromString(load("log.json")) }
}
