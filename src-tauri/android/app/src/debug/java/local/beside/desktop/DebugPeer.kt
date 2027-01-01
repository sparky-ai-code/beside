package local.beside.desktop

import android.app.Activity

/**
 * Debug builds only. The automated emulator tests use it to point Beside at a desktop
 * peer (emulators block the broadcasts discovery uses) and to name files to send
 * without a picker. Release builds do not contain this class.
 */
object DebugPeer {
    /** `id|ip:port|name` from the launch extra `beside_peer`. */
    @JvmStatic
    fun peer(activity: Activity): String? = activity.intent?.getStringExtra("beside_peer")

    /** Comma-separated paths from the launch extra `beside_pick`, used instead of the picker. */
    @JvmStatic
    fun picks(activity: Activity): String? = activity.intent?.getStringExtra("beside_pick")
}
