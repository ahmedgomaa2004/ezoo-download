package com.ezoo.download

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class FilesTest {
    // Simulate Android's MimeTypeMap behavior that caused #101:
    // application/octet-stream -> "bin", application/x-msdownload -> null/"bin"
    private val androidLikeMimeLookup: (String) -> String? = { mime ->
        when (mime) {
            "application/octet-stream" -> "bin"
            "application/x-msdownload" -> "bin"
            "application/pdf" -> "pdf"
            "text/csv" -> "csv"
            else -> null
        }
    }

    @Test
    fun exeFromUrlWithOctetStreamIsNotRenamedToBin_issue101() {
        val name = Files.guessFileName(
            url = "https://example.com/releases/EzooDownload-Setup.exe?token=abc",
            contentDisposition = null,
            mimeType = "application/octet-stream",
            mimeLookup = androidLikeMimeLookup,
        )
        assertEquals("EzooDownload-Setup.exe", name)
    }

    @Test
    fun exeFromContentDispositionWithMsDownloadIsPreserved_issue101() {
        val name = Files.guessFileName(
            url = "https://example.com/download?id=99",
            contentDisposition = "attachment; filename=\"installer.exe\"",
            mimeType = "application/x-msdownload",
            mimeLookup = androidLikeMimeLookup,
        )
        assertEquals("installer.exe", name)
    }

    @Test
    fun exeRfc5987ArabicDispositionIsPreserved_issue101() {
        val name = Files.guessFileName(
            url = "https://example.com/dl",
            contentDisposition = "attachment; filename=fallback.bin; filename*=UTF-8''%D8%A8%D8%B1%D9%86%D8%A7%D9%85%D8%AC.exe",
            mimeType = "application/octet-stream",
            mimeLookup = androidLikeMimeLookup,
        )
        assertEquals("برنامج.exe", name)
    }

    @Test
    fun extensionlessExeMimeGetsExeExtensionNotBin_issue101() {
        val name = Files.guessFileName(
            url = "https://example.com/get-installer",
            contentDisposition = null,
            mimeType = "application/x-msdownload",
            mimeLookup = androidLikeMimeLookup,
        )
        assertEquals("get-installer.exe", name)
    }

    @Test
    fun extensionlessOctetStreamDoesNotForceBin_issue101() {
        val name = Files.guessFileName(
            url = "https://example.com/get-file",
            contentDisposition = null,
            mimeType = "application/octet-stream",
            mimeLookup = androidLikeMimeLookup,
        )
        assertEquals("get-file", name)
    }

    @Test
    fun genuineBinFileKeepsBinExtension() {
        val name = Files.guessFileName(
            url = "https://example.com/firmware.bin",
            contentDisposition = null,
            mimeType = "application/octet-stream",
            mimeLookup = androidLikeMimeLookup,
        )
        assertEquals("firmware.bin", name)
    }

    @Test
    fun plusAndPathTraversalAreHandledSafely() {
        assertEquals(
            "C++Guide.pdf",
            Files.guessFileName(
                url = "https://example.com/C++Guide.pdf",
                contentDisposition = null,
                mimeType = "application/pdf",
                mimeLookup = androidLikeMimeLookup,
            ),
        )
        assertEquals(
            "evil.exe",
            Files.guessFileName(
                url = "https://example.com/dl",
                contentDisposition = "attachment; filename=\"../../evil.exe\"",
                mimeType = "application/octet-stream",
                mimeLookup = androidLikeMimeLookup,
            ),
        )
    }

    @Test
    fun nonGenericMimeAppendsExtensionWhenMissing() {
        val name = Files.guessFileName(
            url = "https://example.com/export",
            contentDisposition = null,
            mimeType = "text/csv; charset=utf-8",
            mimeLookup = androidLikeMimeLookup,
        )
        assertEquals("export.csv", name)
    }

    @Test
    fun longArabicAndEmojiNamesStayWithinUtf8ByteCap_issue96() {
        val longArabic = "م".repeat(200) + ".mp4"
        val cleanArabic = Files.truncateUtf8KeepExt(longArabic)
        assertTrue(cleanArabic.toByteArray(Charsets.UTF_8).size <= Files.MAX_NAME_BYTES)
        assertTrue(cleanArabic.endsWith(".mp4"))

        val longEmoji = "🔥".repeat(100) + ".exe"
        val cleanEmoji = Files.truncateUtf8KeepExt(longEmoji)
        assertTrue(cleanEmoji.toByteArray(Charsets.UTF_8).size <= Files.MAX_NAME_BYTES)
        assertTrue(cleanEmoji.endsWith(".exe"))

        val encodedArabicUrl = "https://example.com/" + "%D9%85".repeat(200) + ".exe"
        val guessed = Files.guessFileName(
            url = encodedArabicUrl,
            contentDisposition = null,
            mimeType = "application/octet-stream",
            mimeLookup = androidLikeMimeLookup,
        )
        assertTrue(guessed.toByteArray(Charsets.UTF_8).size <= Files.MAX_NAME_BYTES)
        assertTrue(guessed.endsWith(".exe"))
    }

    @Test
    fun sha256HexMatchesKnownDigest_issue94() {
        val tmp = java.io.File.createTempFile("ezoo-sha-", ".apk")
        try {
            tmp.writeBytes("abc".toByteArray(Charsets.UTF_8))
            assertEquals(
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                Files.sha256Hex(tmp),
            )
        } finally {
            tmp.delete()
        }
    }
}
