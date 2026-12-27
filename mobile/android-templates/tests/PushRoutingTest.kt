package com.ferryx.mobile

import java.io.File

private fun assertRoute(data: Map<String, String>, expected: PushRouting.Route) {
    val actual = PushRouting.route(data)
    if (actual != expected) throw AssertionError("$data: expected=<$expected> actual=<$actual>")
}

/** `args[0]` is the shared fixture directory, `crates/ferryx-push/fixtures`. */
fun main(args: Array<String>) {
    val fixtures = File(args[0]).listFiles { file -> file.extension == "json" }.orEmpty()
    if (fixtures.size != 8) throw AssertionError("expected the 8 payload fixtures, found ${fixtures.size}")
    for (fixture in fixtures) {
        val kind = fixture.nameWithoutExtension
        if (!fixture.readText().contains("\"kind\": \"$kind\"")) throw AssertionError("$kind is not in its fixture")
        val expected = when (kind) {
            "sealed-envelope" -> PushRouting.Route.SEALED
            "attention-notice" -> PushRouting.Route.ATTENTION
            else -> PushRouting.Route.SIGNAL
        }
        assertRoute(mapOf("kind" to kind), expected)
    }
    assertRoute(mapOf("envelope" to "{}"), PushRouting.Route.AGENT)
    assertRoute(emptyMap(), PushRouting.Route.AGENT)
    assertRoute(mapOf("kind" to "future-kind"), PushRouting.Route.SIGNAL)
    println("PushRoutingTest passed")
}
