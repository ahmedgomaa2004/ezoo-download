package com.ezoo.download

import android.content.Context
import android.content.Intent
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import java.io.ByteArrayOutputStream
import java.io.File
import java.security.MessageDigest
import java.util.Locale

object Files {
    /**
     * Maximum UTF-8 byte length for a file name component (matches Rust engine's
     * `filename::MAX_NAME_BYTES`), leaving headroom under Android/Linux NAME_MAX
     * (255 bytes) for collision suffixes and `.sgpart` / `.audio.sgparts` temp names.
     */
    const val MAX_NAME_BYTES = 180
    private const val MAX_EXT_BYTES = 24

    private val MIME_EXTENSIONS = mapOf(
        "video/mp4" to "mp4",
        "video/webm" to "webm",
        "video/x-matroska" to "mkv",
        "video/mp2t" to "ts",
        "audio/mpeg" to "mp3",
        "audio/mp4" to "m4a",
        "audio/ogg" to "ogg",
        "application/pdf" to "pdf",
        "application/zip" to "zip",
        "application/x-zip-compressed" to "zip",
        "application/x-rar-compressed" to "rar",
        "application/vnd.rar" to "rar",
        "application/x-7z-compressed" to "7z",
        "application/x-msdownload" to "exe",
        "application/vnd.microsoft.portable-executable" to "exe",
        "application/x-dosexec" to "exe",
        "application/x-msdos-program" to "exe",
        "application/x-msi" to "msi",
        "application/vnd.android.package-archive" to "apk",
        "application/x-iso9660-image" to "iso",
        "image/jpeg" to "jpg",
        "image/png" to "png",
        "image/webp" to "webp",
        "text/plain" to "txt",
    )

    private val GENERIC_BINARY_MIMES = setOf(
        "application/octet-stream",
        "binary/octet-stream",
        "application/force-download",
        "application/download",
        "application/x-download",
        "application/unknown",
    )

    /** Truncate [s] on a Unicode codepoint boundary so its UTF-8 encoding is at most [maxBytes]. */
    fun truncateUtf8(s: String, maxBytes: Int): String {
        if (maxBytes <= 0) return ""
        var bytes = 0
        var i = 0
        while (i < s.length) {
            val cp = Character.codePointAt(s, i)
            val charBytes = when {
                cp <= 0x7F -> 1
                cp <= 0x7FF -> 2
                cp <= 0xFFFF -> 3
                else -> 4
            }
            if (bytes + charBytes > maxBytes) break
            bytes += charBytes
            i += Character.charCount(cp)
        }
        return if (i == s.length) s else s.substring(0, i)
    }

    /** Truncate [name] to at most [maxBytes] UTF-8 bytes while preserving a real file extension. */
    fun truncateUtf8KeepExt(name: String, maxBytes: Int = MAX_NAME_BYTES): String {
        if (name.toByteArray(Charsets.UTF_8).size <= maxBytes) return name
        val dot = name.lastIndexOf('.')
        if (dot > 0 && dot < name.length - 1) {
            val stem = name.substring(0, dot)
            val ext = name.substring(dot + 1)
            val extBytes = ext.toByteArray(Charsets.UTF_8).size
            if (ext.isNotEmpty() && extBytes <= MAX_EXT_BYTES && ext.none { it.isWhitespace() } && extBytes + 2 <= maxBytes) {
                val kept = truncateUtf8(stem, maxBytes - extBytes - 1).trimEnd('.', ' ')
                return "${kept.ifEmpty { "_" }}.$ext"
            }
        }
        val kept = truncateUtf8(name, maxBytes).trimEnd('.', ' ')
        return kept.ifEmpty { "download" }
    }

    /** Percent-decode `%XX` UTF-8 escapes while keeping `+` literal (RFC 3986 / RFC 5987). */
    internal fun percentDecodeUtf8(s: String): String {
        if (!s.contains('%')) return s
        val out = ByteArrayOutputStream(s.length)
        var i = 0
        while (i < s.length) {
            if (s[i] == '%' && i + 2 < s.length) {
                val hi = Character.digit(s[i + 1], 16)
                val lo = Character.digit(s[i + 2], 16)
                if (hi >= 0 && lo >= 0) {
                    out.write((hi shl 4) or lo)
                    i += 3
                    continue
                }
            }
            val cp = Character.codePointAt(s, i)
            val count = Character.charCount(cp)
            out.write(s.substring(i, i + count).toByteArray(Charsets.UTF_8))
            i += count
        }
        return out.toString(Charsets.UTF_8.name())
    }

    /** Extract the filename from a `Content-Disposition` header (`filename*=` preferred over `filename=`). */
    internal fun parseContentDisposition(value: String?): String? {
        if (value.isNullOrBlank()) return null
        var plain: String? = null
        var extended: String? = null
        for (rawPart in value.split(';')) {
            val part = rawPart.trim()
            val eq = part.indexOf('=')
            if (eq <= 0) continue
            val key = part.substring(0, eq).trim().lowercase(Locale.ROOT)
            val v = part.substring(eq + 1).trim().trim('"')
            when (key) {
                "filename*" -> {
                    val parts = v.split('\'', limit = 3)
                    val encoded = if (parts.size == 3) parts[2] else v
                    extended = percentDecodeUtf8(encoded)
                }
                "filename" -> {
                    plain = if (v.contains('%')) percentDecodeUtf8(v) else v
                }
            }
        }
        val chosen = (extended ?: plain)?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        return chosen.substringAfterLast('/').substringAfterLast('\\').trim().takeIf { it.isNotEmpty() }
    }

    /** Extract the last non-empty path segment of an HTTP(S) URL. */
    internal fun nameFromUrl(url: String): String? {
        val noQuery = url.substringBefore('#').substringBefore('?')
        val afterScheme = noQuery.indexOf("://").let { if (it >= 0) noQuery.substring(it + 3) else noQuery }
        val slash = afterScheme.indexOf('/')
        if (slash < 0) return null
        val path = afterScheme.substring(slash + 1)
        val last = path.split('/').lastOrNull { it.isNotEmpty() } ?: return null
        return percentDecodeUtf8(last).trim().takeIf { it.isNotEmpty() }
    }

    /**
     * Guess a safe download file name from URL, `Content-Disposition`, and MIME type.
     *
     * Unlike Android's `URLUtil.guessFileName`, this never replaces or appends `.bin`
     * onto explicit extensions (such as `.exe`, `.msi`, `.7z`, `.rar`, `.iso`) when
     * servers send `application/octet-stream` or `application/x-msdownload` (#101),
     * and enforces the UTF-8 byte cap (#96).
     */
    fun guessFileName(
        url: String,
        contentDisposition: String?,
        mimeType: String?,
        mimeLookup: (String) -> String? = { MimeTypeMap.getSingleton().getExtensionFromMimeType(it) },
    ): String {
        val raw = parseContentDisposition(contentDisposition) ?: nameFromUrl(url) ?: "download"
        val stripped = raw.substringAfterLast('/').substringAfterLast('\\')
        val clean = buildString(stripped.length) {
            for (c in stripped) {
                append(
                    when {
                        c in "<>:\"/\\|?*" || c.code < 32 -> '_'
                        else -> c
                    }
                )
            }
        }.trimEnd('.', ' ').trim().ifEmpty { "download" }

        val bounded = truncateUtf8KeepExt(clean, MAX_NAME_BYTES)
        val dot = bounded.lastIndexOf('.')
        val existingExt = if (dot > 0 && dot < bounded.length - 1) bounded.substring(dot + 1) else ""
        val hasExplicitExt = existingExt.isNotEmpty() && existingExt.length <= 16 &&
            existingExt.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' }
        if (hasExplicitExt) {
            return bounded
        }

        val mime = mimeType?.substringBefore(';')?.trim()?.lowercase(Locale.ROOT).orEmpty()
        val ext = MIME_EXTENSIONS[mime] ?: if (mime.isNotEmpty() && mime !in GENERIC_BINARY_MIMES) {
            mimeLookup(mime)?.lowercase(Locale.ROOT)?.takeIf { it.isNotEmpty() && it != "bin" }
        } else {
            null
        }
        if (ext.isNullOrEmpty()) return bounded
        val budget = (MAX_NAME_BYTES - ext.length - 1).coerceAtLeast(1)
        val stem = truncateUtf8(bounded, budget).trimEnd('.', ' ').ifEmpty { "download" }
        return "$stem.$ext"
    }

    /** Compute the lowercase hex SHA-256 of [file]. */
    fun sha256Hex(file: File): String {
        val digest = MessageDigest.getInstance("SHA-256")
        val buf = ByteArray(1 shl 16)
        file.inputStream().use { input ->
            while (true) {
                val n = input.read(buf)
                if (n <= 0) break
                digest.update(buf, 0, n)
            }
        }
        return digest.digest().joinToString("") { "%02x".format(it) }
    }

    /** An intent that opens the file in the app the user picks (null: no file). */
    fun openIntent(ctx: Context, path: String): Intent? {
        val f = File(path)
        if (!f.isFile) return null
        val uri = try {
            FileProvider.getUriForFile(ctx, "${ctx.packageName}.files", f)
        } catch (_: IllegalArgumentException) {
            return null
        }
        val ext = f.extension.lowercase()
        val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "*/*"
        return Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, mime)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
    }

    private val LINK = Regex("""(?i)\b(?:https?|ftp)://[^\s<>"']+|\bmagnet:\?[^\s<>"']+""")

    /** The first link in a shared text ("Look at this: https://..."). */
    fun findLink(text: String?): String? =
        text?.let { LINK.find(it)?.value?.trimEnd('.', ',', ')', ']', '»', '"') }

    fun isLink(text: String): Boolean = LINK.matchEntire(text.trim()) != null
}

/** Sharing a finished file, and opening its folder. */
object FileActions {
    /** The phone's share menu with the file (WhatsApp, Facebook, Bluetooth...). */
    fun share(ctx: android.content.Context, path: String): Boolean {
        val f = File(path)
        if (!f.isFile) return false
        val uri = try {
            FileProvider.getUriForFile(ctx, "${ctx.packageName}.files", f)
        } catch (_: IllegalArgumentException) {
            return false
        }
        val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(f.extension.lowercase()) ?: "application/octet-stream"
        val send = Intent(Intent.ACTION_SEND)
            .setType(mime)
            .putExtra(Intent.EXTRA_STREAM, uri)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        send.clipData = android.content.ClipData.newRawUri(f.name, uri)
        ctx.startActivity(Intent.createChooser(send, L.t("share_with")).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        return true
    }

    /**
     * The folder of the file in the phone's files app. Android has no one
     * way for it: the system's files app on the folder, else a file manager
     * that opens folders.
     */
    @Suppress("DEPRECATION")
    fun openFolder(ctx: android.content.Context, path: String): Boolean {
        val dir = File(path).parentFile ?: return false
        val main = android.os.Environment.getExternalStorageDirectory().path
        val docId = when {
            dir.path == main -> "primary:"
            dir.path.startsWith("$main/") -> "primary:" + dir.path.removePrefix("$main/")
            dir.path.startsWith("/storage/") -> dir.path.removePrefix("/storage/").let { it.substringBefore('/') + ":" + it.substringAfter('/', "") }
            else -> null
        }
        if (docId != null) {
            val uri = android.provider.DocumentsContract.buildDocumentUri("com.android.externalstorage.documents", docId)
            val tries = listOf(
                Intent(Intent.ACTION_VIEW).setDataAndType(uri, android.provider.DocumentsContract.Document.MIME_TYPE_DIR),
                Intent(Intent.ACTION_VIEW).setDataAndType(uri, "resource/folder"),
            )
            for (i in tries) {
                i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION)
                try {
                    ctx.startActivity(i)
                    return true
                } catch (_: Exception) {
                }
            }
        }
        return false
    }
}
