package com.ezoo.download

import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.os.Build
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import com.ezoo.download.engine.Engine
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.security.MessageDigest
import java.util.Locale

/**
 * The app updates itself, like the Windows program (updates can't be
 * turned off): it looks for a newer version when it starts and every few
 * hours, downloads it (signed by Ezoo Download, checked by its SHA-256) and
 * installs it. Android asks the user to allow it the first time; on Android
 * 12 and newer the later updates install by themselves.
 */
object Updater {
    sealed class State {
        data object Idle : State()
        data object Checking : State()
        data class Latest(val version: String) : State()
        data class Downloading(val version: String, val permille: Int) : State()
        data class Ready(val version: String, val apk: String, val sha256: String = "") : State()
        data object Installing : State()
        data class Failed(val why: String) : State()
    }

    var state by mutableStateOf<State>(State.Idle)
        private set

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private var started = false
    private var busy = false
    private var pendingApk: String? = null
    private var pendingSha256: String = ""

    /** "arm64" or "arm32": which APK fits this phone. */
    private fun abi(): String = if (Build.SUPPORTED_ABIS.any { it == "arm64-v8a" }) "arm64" else "arm32"

    fun current(ctx: Context): String = try {
        ctx.packageManager.getPackageInfo(ctx.packageName, 0).versionName ?: ""
    } catch (_: Exception) {
        ""
    }

    /** Looks now and then every six hours, as long as the app runs. */
    fun startAuto(ctx: Context) {
        if (started) return
        started = true
        val app = ctx.applicationContext
        scope.launch {
            delay(8_000)
            while (isActive) {
                check(app, quiet = true)
                delay(6 * 3600_000L)
            }
        }
    }

    /** Look for a newer version; download and install it when there is one. */
    fun check(ctx: Context, quiet: Boolean = false) {
        if (busy) return
        val ready = state
        if (ready is State.Ready && File(ready.apk).isFile) {
            install(ctx, ready.apk, ready.version, ready.sha256)
            return
        }
        busy = true
        val app = ctx.applicationContext
        scope.launch {
            try {
                if (!quiet) state = State.Checking
                val found = withContext(Dispatchers.IO) { JSONObject(Engine.updateCheck(abi())) }
                if (found.has("error")) {
                    state = if (quiet) State.Idle else State.Failed(found.getString("error"))
                    return@launch
                }
                val version = found.optString("version")
                val expectedSha = found.optString("sha256").trim().lowercase(Locale.ROOT)
                if (version.isEmpty()) {
                    state = State.Latest(current(app))
                    return@launch
                }
                state = State.Downloading(version, -1)
                val watch = launch {
                    while (isActive) {
                        state = State.Downloading(version, Engine.updateProgress())
                        delay(400)
                    }
                }
                val dir = File(app.cacheDir, "update")
                val path = withContext(Dispatchers.IO) { Engine.updateDownload(found.toString(), dir.path) }
                watch.cancel()
                if (path.startsWith("!")) {
                    state = State.Failed(path.removePrefix("!"))
                    return@launch
                }
                pendingApk = path
                pendingSha256 = expectedSha
                state = State.Ready(version, path, expectedSha)
                install(app, path, version, expectedSha)
            } catch (e: Exception) {
                state = State.Failed(e.message ?: e.toString())
            } finally {
                busy = false
            }
        }
    }

    /** Hand the APK to Android's installer (an update of this very app). */
    fun install(ctx: Context, apk: String, version: String, expectedSha256: String = "") {
        val app = ctx.applicationContext
        val expected = expectedSha256.trim().lowercase(Locale.ROOT)
        state = State.Installing
        scope.launch {
            try {
                withContext(Dispatchers.IO) {
                    val f = File(apk)
                    val expectedSize = f.length()
                    if (!f.isFile || expectedSize <= 0L) {
                        throw IOException("the downloaded update file is missing or empty")
                    }
                    // Verify on-disk integrity before opening a PackageInstaller session so a
                    // truncated or corrupted APK never fails inside Android's v2 signature check.
                    if (expected.isNotEmpty() && !Files.sha256Hex(f).equals(expected, ignoreCase = true)) {
                        f.delete()
                        pendingApk = null
                        pendingSha256 = ""
                        throw IOException("the downloaded update was changed on the disk, so it is not installed")
                    }
                    val pi = app.packageManager.packageInstaller
                    val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL)
                    params.setAppPackageName(app.packageName)
                    // Android 12 and newer: no question when this app
                    // installed the version that is there
                    if (Build.VERSION.SDK_INT >= 31) params.setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
                    if (Build.VERSION.SDK_INT >= 33) params.setPackageSource(PackageInstaller.PACKAGE_SOURCE_DOWNLOADED_FILE)
                    params.setSize(expectedSize)
                    val id = pi.createSession(params)
                    var committed = false
                    try {
                        pi.openSession(id).use { s ->
                            val digest = MessageDigest.getInstance("SHA-256")
                            var written = 0L
                            s.openWrite("ezoo.apk", 0, expectedSize).use { out ->
                                val buf = ByteArray(1 shl 16)
                                f.inputStream().use { input ->
                                    while (true) {
                                        val n = input.read(buf)
                                        if (n <= 0) break
                                        out.write(buf, 0, n)
                                        digest.update(buf, 0, n)
                                        written += n
                                    }
                                }
                                if (written != expectedSize) {
                                    throw IOException("update copy was truncated ($written of $expectedSize bytes)")
                                }
                                if (expected.isNotEmpty()) {
                                    val got = digest.digest().joinToString("") { "%02x".format(it) }
                                    if (!got.equals(expected, ignoreCase = true)) {
                                        f.delete()
                                        pendingApk = null
                                        pendingSha256 = ""
                                        throw IOException("the downloaded update failed SHA-256 verification during install")
                                    }
                                }
                                s.fsync(out)
                            }
                            val flags = PendingIntent.FLAG_UPDATE_CURRENT or (if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0)
                            val done = PendingIntent.getBroadcast(
                                app, 7, Intent(app, UpdateReceiver::class.java).putExtra("version", version), flags,
                            )
                            s.commit(done.intentSender)
                            committed = true
                        }
                    } finally {
                        if (!committed) {
                            runCatching { pi.abandonSession(id) }
                        }
                    }
                }
            } catch (e: Exception) {
                state = State.Failed(e.message ?: e.toString())
            }
        }
    }

    private fun cachedApk(ctx: Context): String? =
        pendingApk?.takeIf { File(it).isFile }
            ?: File(ctx.cacheDir, "update").listFiles()?.firstOrNull { it.isFile && it.name.endsWith(".apk", ignoreCase = true) }?.path

    /** The installer answered (UpdateReceiver). */
    internal fun answered(ctx: Context, status: Int, message: String?, confirm: Intent?, version: String) {
        when (status) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                val ready = state
                state = if (ready is State.Installing || ready is State.Ready) {
                    val apk = (ready as? State.Ready)?.apk ?: cachedApk(ctx) ?: ""
                    val sha = (ready as? State.Ready)?.sha256?.ifEmpty { pendingSha256 } ?: pendingSha256
                    State.Ready(version, apk, sha)
                } else ready
                if (confirm == null) return
                confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                if (MainActivity.visible) {
                    try {
                        ctx.startActivity(confirm)
                        return
                    } catch (_: Exception) {
                    }
                }
                // the app is not on the screen: a notification asks
                val tap = PendingIntent.getActivity(
                    ctx, 8, confirm,
                    PendingIntent.FLAG_UPDATE_CURRENT or (if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0),
                )
                val n = NotificationCompat.Builder(ctx, EzooApp.CH_DONE)
                    .setSmallIcon(R.drawable.ic_notify)
                    .setContentTitle(L.t("n_upd_title"))
                    .setContentText(L.t("n_upd_text", version))
                    .setContentIntent(tap)
                    .setAutoCancel(true)
                    .build()
                try {
                    NotificationManagerCompat.from(ctx).notify(999, n)
                } catch (_: SecurityException) {
                }
            }
            PackageInstaller.STATUS_SUCCESS -> {
                pendingApk = null
                pendingSha256 = ""
                state = State.Latest(version)
            }
            PackageInstaller.STATUS_FAILURE_ABORTED -> {
                // the user said no: the update waits (it can't be skipped)
                val apk = cachedApk(ctx)
                state = if (apk != null) State.Ready(version, apk, pendingSha256) else State.Idle
            }
            else -> state = State.Failed(message ?: "status $status")
        }
    }
}

/** Android's installer tells how the update went. */
class UpdateReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)
        val message = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
        @Suppress("DEPRECATION")
        val confirm = if (Build.VERSION.SDK_INT >= 33) intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
        else intent.getParcelableExtra(Intent.EXTRA_INTENT)
        Updater.answered(context, status, message, confirm, intent.getStringExtra("version") ?: "")
    }
}
