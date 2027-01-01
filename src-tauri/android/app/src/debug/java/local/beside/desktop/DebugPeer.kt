package local.beside.desktop

import android.app.Activity
import java.io.File

/**
 * Debug builds only. The automated emulator tests use it to point Beside at a desktop
 * peer (emulators block the broadcasts discovery uses) and to name files to send
 * without a picker. Release builds do not contain this class.
 */
object DebugPeer {
    /** `id|ip:port|name` from the launch extra `beside_peer`. */
    @JvmStatic
    fun peer(activity: Activity): String? = activity.intent?.getStringExtra("beside_peer")

    /** Comma-separated paths from the test's file `beside-test/pick.txt` in the app's private folder. */
    @JvmStatic
    fun picks(activity: Activity): String? {
        val file = File(activity.filesDir, "beside-test/pick.txt")
        return if (file.isFile) file.readText().trim() else null
    }
}
