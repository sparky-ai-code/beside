package local.beside.desktop

import android.app.Activity
import android.app.DownloadManager
import android.content.ContentUris
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.system.Os
import android.system.OsConstants
import android.webkit.MimeTypeMap
import androidx.activity.result.ActivityResult
import androidx.core.content.ContextCompat
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.util.UUID

/**
 * What Rust asks of Android: the pickers, the Share menu, opening files, saving
 * downloads into Download/Beside, the foreground notification and the Wi-Fi lock.
 * Rust calls these by name; see src-tauri/src/android.rs.
 */
@TauriPlugin(
    permissions = [
        Permission(strings = ["android.permission.NEARBY_WIFI_DEVICES"], alias = "nearby"),
        Permission(strings = ["android.permission.POST_NOTIFICATIONS"], alias = "notify"),
        Permission(strings = ["android.permission.WRITE_EXTERNAL_STORAGE"], alias = "storage"),
    ]
)
class BesidePlugin(private val activity: Activity) : Plugin(activity) {
    private var multicastLock: WifiManager.MulticastLock? = null

    private class Row(val id: String, val name: String, val mime: String, val size: Long)

    companion object {
        private const val ROOT = "Beside"
        private const val MAX_FILES = 5000
        private const val MAX_DEPTH = 16

        @Volatile
        private var sharePending: List<Uri> = emptyList()

        /** The Cancel button on the transfer notification, as the transfer's id. */
        @Volatile
        var cancelRequest: String? = null

        /** Remembers files that came in through the Share menu until a friend is chosen. */
        fun noteIntent(intent: Intent?) {
            if (intent == null) return
            val uris = ArrayList<Uri>()
            when (intent.action) {
                Intent.ACTION_SEND -> {
                    @Suppress("DEPRECATION")
                    val one = intent.getParcelableExtra<Uri>(Intent.EXTRA_STREAM)
                    one?.let { uris.add(it) }
                }
                Intent.ACTION_SEND_MULTIPLE -> {
                    @Suppress("DEPRECATION")
                    val many = intent.getParcelableArrayListExtra<Uri>(Intent.EXTRA_STREAM)
                    many?.let { uris.addAll(it) }
                }
            }
            if (uris.isNotEmpty()) sharePending = uris
        }
    }

    // ------------------------------------------------------------ picking and sharing

    @Command
    fun pick(invoke: Invoke) {
        // Debug builds can name the files instead, so the emulator tests need no picker.
        val named = debugHook("picks") as? String
        if (named != null) {
            val out = JSONArray()
            try {
                for (path in named.split(",").filter { it.isNotBlank() }) {
                    val file = File(path.trim())
                    walkLocal(file, file.name, 0, out)
                }
                invoke.resolve(JSObject().put("files", out))
            } catch (e: IOException) {
                invoke.reject(e.message ?: "Couldn't read the files.")
            }
            return
        }
        val kind = invoke.getArgs().getString("kind", "files") ?: "files"
        val intent = if (kind == "folder") {
            Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
        } else {
            Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).apply {
                type = "*/*"
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                if (kind == "photos") putExtra(Intent.EXTRA_MIME_TYPES, arrayOf("image/*", "video/*"))
            }
        }
        startActivityForResult(invoke, intent, "picked")
    }

    @ActivityCallback
    fun picked(invoke: Invoke, result: ActivityResult) {
        val kind = invoke.getArgs().getString("kind", "files") ?: "files"
        val data = result.data
        if (result.resultCode != Activity.RESULT_OK || data == null) {
            invoke.resolve(JSObject().put("files", JSONArray()))
            return
        }
        Thread {
            try {
                val out = JSONArray()
                if (kind == "folder") {
                    val tree = data.data ?: throw IOException("No folder was chosen.")
                    val rootId = DocumentsContract.getTreeDocumentId(tree)
                    val name = displayName(DocumentsContract.buildDocumentUriUsingTree(tree, rootId)) ?: "Folder"
                    walkTree(tree, rootId, name, 0, out)
                } else {
                    val uris = ArrayList<Uri>()
                    data.clipData?.let { clip ->
                        for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let { uris.add(it) }
                    }
                    if (uris.isEmpty()) data.data?.let { uris.add(it) }
                    for (uri in uris) out.put(describe(uri))
                }
                invoke.resolve(JSObject().put("files", out))
            } catch (e: Exception) {
                invoke.reject(e.message ?: "Couldn't read the files.")
            }
        }.start()
    }

    @Command
    fun takeShared(invoke: Invoke) {
        val uris = sharePending
        sharePending = emptyList()
        Thread {
            try {
                val out = JSONArray()
                for (uri in uris) out.put(describe(uri))
                invoke.resolve(JSObject().put("files", out))
            } catch (e: Exception) {
                invoke.reject(e.message ?: "Couldn't read the shared files.")
            }
        }.start()
    }

    @Command
    fun sharedCount(invoke: Invoke) {
        invoke.resolve(JSObject().put("count", sharePending.size))
    }

    private fun walkTree(tree: Uri, docId: String, rel: String, depth: Int, out: JSONArray) {
        if (depth >= MAX_DEPTH) throw IOException("The folder $rel is nested too deeply.")
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(tree, docId)
        val projection = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE,
            DocumentsContract.Document.COLUMN_SIZE,
        )
        val rows = ArrayList<Row>()
        activity.contentResolver.query(children, projection, null, null, null)?.use { c ->
            while (c.moveToNext()) {
                val id = c.getString(0) ?: continue
                val name = c.getString(1) ?: continue
                val mime = c.getString(2) ?: ""
                rows.add(Row(id, name, mime, if (c.isNull(3)) -1L else c.getLong(3)))
            }
        }
        for (row in rows) {
            val childRel = "$rel/${row.name}"
            if (row.mime == DocumentsContract.Document.MIME_TYPE_DIR) {
                walkTree(tree, row.id, childRel, depth + 1, out)
            } else {
                if (out.length() >= MAX_FILES) throw IOException("That is more than $MAX_FILES files. Send them in smaller groups.")
                val uri = DocumentsContract.buildDocumentUriUsingTree(tree, row.id)
                val size = if (row.size >= 0) row.size else sizeOf(uri)
                out.put(JSONObject().put("uri", uri.toString()).put("path", childRel).put("size", size))
            }
        }
    }

    /** Lists a file or folder on disk (debug builds only). Symbolic links are skipped. */
    private fun walkLocal(file: File, rel: String, depth: Int, out: JSONArray) {
        if (isLink(file)) return
        if (file.isDirectory) {
            if (depth >= MAX_DEPTH) throw IOException("The folder $rel is nested too deeply.")
            file.listFiles()?.sortedBy { it.name }?.forEach { walkLocal(it, "$rel/${it.name}", depth + 1, out) }
        } else if (file.isFile) {
            if (out.length() >= MAX_FILES) throw IOException("That is more than $MAX_FILES files. Send them in smaller groups.")
            out.put(JSONObject().put("uri", file.absolutePath).put("path", rel).put("size", file.length()))
        }
    }

    private fun isLink(file: File): Boolean = try {
        OsConstants.S_ISLNK(Os.lstat(file.path).st_mode)
    } catch (e: Exception) {
        false
    }

    private fun describe(uri: Uri): JSONObject {
        val name = displayName(uri) ?: uri.lastPathSegment ?: "File"
        return JSONObject().put("uri", uri.toString()).put("path", name).put("size", sizeOf(uri))
    }

    private fun displayName(uri: Uri): String? =
        activity.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) c.getString(0) else null
        }

    /** The size a provider reports, from the open file when it can tell (-1 when not known). */
    private fun sizeOf(uri: Uri): Long {
        try {
            activity.contentResolver.openFileDescriptor(uri, "r")?.use { pfd ->
                if (pfd.statSize >= 0) return pfd.statSize
            }
        } catch (e: Exception) {
            // Fall through to the provider's own count.
        }
        return activity.contentResolver.query(uri, arrayOf(OpenableColumns.SIZE), null, null, null)?.use { c ->
            if (c.moveToFirst() && !c.isNull(0)) c.getLong(0) else -1L
        } ?: -1L
    }

    /** Opens a picked or shared file for reading, or a file path in debug builds. */
    @Command
    fun openUri(invoke: Invoke) {
        val uri = invoke.getArgs().getString("uri")
        if (uri == null) {
            invoke.reject("No file was named.")
            return
        }
        try {
            val pfd = if (uri.startsWith("content://")) {
                activity.contentResolver.openFileDescriptor(Uri.parse(uri), "r")
            } else {
                ParcelFileDescriptor.open(File(uri), ParcelFileDescriptor.MODE_READ_ONLY)
            }
            invoke.resolve(JSObject().put("fd", pfd?.detachFd() ?: -1))
        } catch (e: Exception) {
            invoke.reject("That file can't be opened.")
        }
    }

    // ------------------------------------------------------------ saving

    /** Relative path MediaStore uses for a folder inside Download/Beside. */
    private fun relativePath(folder: String): String =
        if (folder.isEmpty()) "Download/$ROOT/" else "Download/$ROOT/$folder/"

    private fun legacyDir(folder: String): File {
        val downloads = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
        return if (folder.isEmpty()) File(downloads, ROOT) else File(downloads, "$ROOT/$folder")
    }

    private fun mimeFor(name: String): String {
        val ext = if (name.contains('.')) name.substringAfterLast('.').lowercase() else ""
        return MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "application/octet-stream"
    }

    /** "name.ext", then "name (2).ext", "name (3).ext"… as the desktop does. */
    private fun numbered(name: String, n: Int): String {
        if (n == 1) return name
        val dot = name.lastIndexOf('.')
        return if (dot > 0) "${name.substring(0, dot)} ($n)${name.substring(dot)}" else "$name ($n)"
    }

    /** Opens a new download for writing. It stays hidden until `publish`. */
    @Command
    fun createDownload(invoke: Invoke) {
        val args = invoke.getArgs()
        val folder = (args.getString("folder", "") ?: "").trim('/')
        val name = args.getString("name")
        if (name == null) {
            invoke.reject("No name was given.")
            return
        }
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                val values = ContentValues().apply {
                    put(MediaStore.Downloads.DISPLAY_NAME, "$name.part")
                    put(MediaStore.Downloads.MIME_TYPE, mimeFor(name))
                    put(MediaStore.Downloads.RELATIVE_PATH, relativePath(folder))
                    put(MediaStore.Downloads.IS_PENDING, 1)
                }
                val uri = activity.contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                    ?: throw IOException("Android would not make the file.")
                val pfd = activity.contentResolver.openFileDescriptor(uri, "w")
                    ?: throw IOException("Android would not open the file.")
                invoke.resolve(JSObject().put("fd", pfd.detachFd()).put("uri", uri.toString()))
            } else {
                val dir = legacyDir(folder)
                dir.mkdirs()
                val part = File(dir, ".beside-${UUID.randomUUID()}.part")
                val pfd = ParcelFileDescriptor.open(part, ParcelFileDescriptor.MODE_READ_WRITE or ParcelFileDescriptor.MODE_CREATE)
                invoke.resolve(JSObject().put("fd", pfd.detachFd()).put("uri", part.absolutePath))
            }
        } catch (e: Exception) {
            invoke.reject(e.message ?: "Couldn't save the file.")
        }
    }

    /** Gives a finished download its real name, never one already taken, and shows it in Files and Gallery. */
    @Command
    fun publish(invoke: Invoke) {
        val args = invoke.getArgs()
        val uri = args.getString("uri")
        val name = args.getString("name")
        val folder = (args.getString("folder", "") ?: "").trim('/')
        if (uri == null || name == null) {
            invoke.reject("Nothing to publish.")
            return
        }
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                val target = Uri.parse(uri)
                val rel = relativePath(folder)
                var n = 1
                while (true) {
                    val candidate = numbered(name, n)
                    val values = ContentValues().apply {
                        put(MediaStore.Downloads.DISPLAY_NAME, candidate)
                        put(MediaStore.Downloads.IS_PENDING, 0)
                    }
                    try {
                        if (!taken(rel, candidate)) {
                            activity.contentResolver.update(target, values, null, null)
                            break
                        }
                    } catch (e: IllegalStateException) {
                        // The name was taken after all: try the next one.
                    }
                    n++
                    if (n > 9999) throw IOException("too many files with the same name")
                }
                invoke.resolve(JSObject().put("uri", uri))
            } else {
                val dir = legacyDir(folder)
                var n = 1
                var target = File(dir, name)
                while (target.exists()) {
                    n++
                    if (n > 9999) throw IOException("too many files with the same name")
                    target = File(dir, numbered(name, n))
                }
                if (!File(uri).renameTo(target)) throw IOException("Android would not rename the file.")
                MediaScannerConnection.scanFile(activity, arrayOf(target.absolutePath), arrayOf(mimeFor(name)), null)
                invoke.resolve(JSObject().put("uri", target.absolutePath))
            }
        } catch (e: Exception) {
            invoke.reject(e.message ?: "Couldn't save the file.")
        }
    }

    private fun taken(rel: String, name: String): Boolean =
        activity.contentResolver.query(
            MediaStore.Downloads.EXTERNAL_CONTENT_URI,
            arrayOf(MediaStore.Downloads._ID),
            "${MediaStore.Downloads.RELATIVE_PATH}=? AND ${MediaStore.Downloads.DISPLAY_NAME}=?",
            arrayOf(rel, name),
            null,
        )?.use { it.count > 0 } ?: false

    /** Removes a download that did not finish. */
    @Command
    fun discard(invoke: Invoke) {
        val uri = invoke.getArgs().getString("uri")
        try {
            if (uri != null) {
                if (uri.startsWith("content://")) activity.contentResolver.delete(Uri.parse(uri), null, null)
                else File(uri).delete()
            }
        } catch (e: Exception) {
            // Nothing more to do: the entry stays hidden until the next start removes it.
        }
        invoke.resolve()
    }

    /** Removes downloads an earlier run left unfinished. Beside only ever names its own unfinished files `.part`. */
    @Command
    fun cleanupPending(invoke: Invoke) {
        if (Build.VERSION.SDK_INT >= 29) {
            try {
                val collection = MediaStore.Downloads.EXTERNAL_CONTENT_URI
                activity.contentResolver.query(
                    collection,
                    arrayOf(MediaStore.Downloads._ID),
                    "${MediaStore.Downloads.DISPLAY_NAME} LIKE ?",
                    arrayOf("%.part"),
                    null,
                )?.use { c ->
                    while (c.moveToNext()) {
                        activity.contentResolver.delete(ContentUris.withAppendedId(collection, c.getLong(0)), null, null)
                    }
                }
            } catch (e: Exception) {
                // Best effort: the files stay hidden from the person either way.
            }
        }
        invoke.resolve()
    }

    @Command
    fun openDownloads(invoke: Invoke) {
        val folder = Intent(Intent.ACTION_VIEW)
            .setDataAndType(
                Uri.parse("content://com.android.externalstorage.documents/document/primary%3ADownload%2F$ROOT"),
                DocumentsContract.Document.MIME_TYPE_DIR,
            )
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        try {
            activity.startActivity(folder)
        } catch (e: Exception) {
            try {
                activity.startActivity(Intent(DownloadManager.ACTION_VIEW_DOWNLOADS).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
            } catch (e2: Exception) {
                // No app can show the folder. Nothing else to do.
            }
        }
        invoke.resolve()
    }

    // ------------------------------------------------------------ network and service

    /** Holds Wi-Fi multicast open while Beside is visible to friends. */
    @Command
    fun multicast(invoke: Invoke) {
        val on = invoke.getArgs().getBoolean("on", false) ?: false
        val wifi = activity.applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        synchronized(this) {
            if (on) {
                if (multicastLock == null) {
                    multicastLock = wifi.createMulticastLock("beside").apply {
                        setReferenceCounted(false)
                        acquire()
                    }
                }
            } else {
                multicastLock?.let { if (it.isHeld) it.release() }
                multicastLock = null
            }
        }
        invoke.resolve()
    }

    /** Starts, updates or stops the foreground service that keeps a transfer going in the background. */
    @Command
    fun foreground(invoke: Invoke) {
        val args = invoke.getArgs()
        val active = args.getBoolean("active", false) ?: false
        try {
            if (active) {
                val intent = Intent(activity, BesideService::class.java)
                    .putExtra("id", args.getString("id", "") ?: "")
                    .putExtra("title", args.getString("title", "Beside") ?: "Beside")
                    .putExtra("text", args.getString("text", "") ?: "")
                    .putExtra("percent", args.getInteger("percent", -1))
                ContextCompat.startForegroundService(activity, intent)
            } else {
                activity.stopService(Intent(activity, BesideService::class.java))
            }
        } catch (e: Exception) {
            // Android may refuse to start a service from the background. The transfer carries on.
        }
        invoke.resolve()
    }

    @Command
    fun takeCancel(invoke: Invoke) {
        val id = cancelRequest
        cancelRequest = null
        invoke.resolve(JSObject().put("id", id))
    }

    /** Test-only peer address from a debug build (see DebugPeer). Release builds return nothing. */
    @Command
    fun debugPeer(invoke: Invoke) {
        invoke.resolve(JSObject().put("peer", debugHook("peer") as? String))
    }

    /** Looks up a debug-only hook by name. Release builds do not have the class, so this finds nothing. */
    private fun debugHook(name: String): Any? = try {
        Class.forName("local.beside.desktop.DebugPeer").getMethod(name, Activity::class.java).invoke(null, activity)
    } catch (e: ReflectiveOperationException) {
        null
    }

    /** The phone's model, which friends see as this device's name. */
    @Command
    fun deviceName(invoke: Invoke) {
        invoke.resolve(JSObject().put("name", Build.MODEL))
    }

    // ------------------------------------------------------------ permissions

    @Command
    fun ensurePermissions(invoke: Invoke) {
        val aliases = ArrayList<String>()
        if (Build.VERSION.SDK_INT >= 33) {
            aliases.add("nearby")
            aliases.add("notify")
        }
        if (Build.VERSION.SDK_INT < 29) aliases.add("storage")
        if (aliases.isEmpty()) {
            invoke.resolve(JSObject().put("granted", true))
            return
        }
        requestPermissionForAliases(aliases.toTypedArray(), invoke, "permissionsDone")
    }

    @PermissionCallback
    fun permissionsDone(invoke: Invoke) {
        invoke.resolve(JSObject().put("granted", granted()))
    }

    private fun granted(): Boolean {
        val nearby = Build.VERSION.SDK_INT < 33 ||
            ContextCompat.checkSelfPermission(activity, "android.permission.NEARBY_WIFI_DEVICES") == PackageManager.PERMISSION_GRANTED
        val storage = Build.VERSION.SDK_INT >= 29 ||
            ContextCompat.checkSelfPermission(activity, "android.permission.WRITE_EXTERNAL_STORAGE") == PackageManager.PERMISSION_GRANTED
        return nearby && storage
    }
}
