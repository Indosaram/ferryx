package com.ferryx.mobile

/**
 * Tells a relay mail signal from an agent push. Relay signals carry a `kind`
 * (`crates/ferryx-push/fixtures`); agent pushes carry a sealed `envelope` without one.
 */
object PushRouting {
    enum class Route {
        /** Only the native signal entry handles it; unknown kinds are ignored there. */
        SIGNAL,
        /** Shown with its own text, then handed to the native entry. */
        ATTENTION,
        /** A sealed envelope from the relay: shown like an agent push, then handed on. */
        SEALED,
        AGENT,
    }

    fun route(data: Map<String, String>): Route = when (data["kind"]) {
        null -> Route.AGENT
        "sealed-envelope" -> Route.SEALED
        "attention-notice" -> Route.ATTENTION
        else -> Route.SIGNAL
    }
}
