package com.pocketrisu.app

import android.content.ContentValues
import android.graphics.Color
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.provider.MediaStore
import android.view.View
import android.webkit.CookieManager
import android.webkit.URLUtil
import android.webkit.WebView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

class MainActivity : TauriActivity() {
  private val downloadExecutor = Executors.newSingleThreadExecutor()
  @Volatile private var activeWebView: WebView? = null

  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge(
      statusBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
      navigationBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
    )
    super.onCreate(savedInstanceState)

    val contentView = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(contentView) { view, windowInsets ->
      val insets = windowInsets.getInsets(
        WindowInsetsCompat.Type.systemBars() or
          WindowInsetsCompat.Type.displayCutout() or
          WindowInsetsCompat.Type.ime()
      )
      view.setPadding(insets.left, insets.top, insets.right, insets.bottom)
      WindowInsetsCompat.CONSUMED
    }
    ViewCompat.requestApplyInsets(contentView)

    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        val webView = activeWebView
        if (webView == null) {
          moveTaskToBack(true)
          return
        }
        webView.evaluateJavascript(
          "(function(){try{return Boolean(window.__pocketrisuHandleBack&&window.__pocketrisuHandleBack());}catch(e){return false;}})()"
        ) { raw ->
          if (raw == "true") {
            return@evaluateJavascript
          }
          if (webView.canGoBack()) {
            webView.goBack()
            return@evaluateJavascript
          }
          moveTaskToBack(true)
        }
      }
    })
  }

  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    activeWebView = webView
    webView.setDownloadListener { url, userAgent, contentDisposition, mimetype, _ ->
      if (!url.startsWith("http://") && !url.startsWith("https://")) {
        return@setDownloadListener
      }
      val cookie = CookieManager.getInstance().getCookie(url)
      downloadExecutor.execute {
        saveHttpDownload(url, userAgent, contentDisposition, mimetype, cookie)
      }
    }
  }

  override fun onDestroy() {
    activeWebView = null
    downloadExecutor.shutdown()
    super.onDestroy()
  }

  private fun effectivePort(url: URL): Int {
    if (url.port != -1) return url.port
    return if (url.protocol.equals("https", ignoreCase = true)) 443 else 80
  }

  private fun isSameOrigin(a: URL, b: URL): Boolean {
    return a.protocol.equals(b.protocol, ignoreCase = true) &&
      a.host.equals(b.host, ignoreCase = true) &&
      effectivePort(a) == effectivePort(b)
  }

  private fun openFollowingSafeRedirects(
    initialUrl: String,
    userAgent: String?,
    cookie: String?,
  ): Pair<HttpURLConnection, String> {
    val originUrl = URL(initialUrl)
    var currentUrl = originUrl
    for (hop in 0..5) {
      val conn = (currentUrl.openConnection() as HttpURLConnection).apply {
        instanceFollowRedirects = false
        connectTimeout = 15_000
        readTimeout = 300_000
        setRequestProperty("X-PocketRisu-Consume", "1")
        if (!cookie.isNullOrEmpty() && isSameOrigin(originUrl, currentUrl)) {
          setRequestProperty("Cookie", cookie)
        }
        if (!userAgent.isNullOrEmpty()) {
          setRequestProperty("User-Agent", userAgent)
        }
      }
      val code = conn.responseCode
      if (code in 300..399 && code != HttpURLConnection.HTTP_NOT_MODIFIED) {
        val location = conn.getHeaderField("Location")
        conn.disconnect()
        if (location.isNullOrBlank()) {
          throw IllegalStateException("Redirect without Location (HTTP $code)")
        }
        val nextUrl = URL(currentUrl, location)
        if (!nextUrl.protocol.equals("http", ignoreCase = true) &&
          !nextUrl.protocol.equals("https", ignoreCase = true)
        ) {
          throw IllegalStateException("Unsupported redirect scheme: ${nextUrl.protocol}")
        }
        currentUrl = nextUrl
        continue
      }
      return conn to currentUrl.toString()
    }
    throw IllegalStateException("Too many redirects")
  }

  private fun saveHttpDownload(
    url: String,
    userAgent: String?,
    contentDisposition: String?,
    mimetype: String?,
    cookie: String?,
  ) {
    var conn: HttpURLConnection? = null
    try {
      val (opened, finalUrl) = openFollowingSafeRedirects(url, userAgent, cookie)
      conn = opened
      val code = conn.responseCode
      if (code !in 200..299) {
        throw IllegalStateException("HTTP $code")
      }
      val headerDisposition = conn.getHeaderField("Content-Disposition") ?: contentDisposition
      val rawMime = (conn.contentType ?: mimetype ?: "application/octet-stream")
        .substringBefore(';')
        .trim()
        .ifEmpty { "application/octet-stream" }
      val fileName = resolveDownloadFileName(finalUrl, headerDisposition, rawMime)

      conn.inputStream.use { input ->
        writeToDownloads(input, fileName, rawMime)
      }

      runOnUiThread {
        Toast.makeText(applicationContext, "Saved to Downloads: $fileName", Toast.LENGTH_LONG).show()
      }
    } catch (err: Exception) {
      runOnUiThread {
        Toast.makeText(
          applicationContext,
          "Download failed: ${err.message ?: "unknown error"}",
          Toast.LENGTH_LONG,
        ).show()
      }
    } finally {
      conn?.disconnect()
    }
  }

  private fun writeToDownloads(input: InputStream, fileName: String, mimeType: String) {
    val buffer = ByteArray(64 * 1024)
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
      val values = ContentValues().apply {
        put(MediaStore.Downloads.DISPLAY_NAME, fileName)
        put(MediaStore.Downloads.MIME_TYPE, mimeType)
        put(MediaStore.Downloads.IS_PENDING, 1)
      }
      val resolver = contentResolver
      val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
        ?: throw IllegalStateException("Failed to create Downloads entry")
      try {
        resolver.openOutputStream(uri)?.use { output ->
          while (true) {
            val read = input.read(buffer)
            if (read <= 0) break
            output.write(buffer, 0, read)
          }
        } ?: throw IllegalStateException("Failed to open Downloads output stream")
        val completed = ContentValues().apply {
          put(MediaStore.Downloads.IS_PENDING, 0)
        }
        resolver.update(uri, completed, null, null)
      } catch (err: Exception) {
        resolver.delete(uri, null, null)
        throw err
      }
      return
    }

    val dir = getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: filesDir
    dir.mkdirs()
    val target = uniqueDownloadFile(dir, fileName)
    FileOutputStream(target).use { output ->
      while (true) {
        val read = input.read(buffer)
        if (read <= 0) break
        output.write(buffer, 0, read)
      }
    }
  }

  private fun resolveDownloadFileName(
    url: String,
    contentDisposition: String?,
    mimeType: String,
  ): String {
    if (!contentDisposition.isNullOrBlank()) {
      val rfc5987 = Regex("""filename\*\s*=\s*UTF-8''([^;\s]+)""", RegexOption.IGNORE_CASE)
        .find(contentDisposition)
        ?.groupValues
        ?.getOrNull(1)
      if (!rfc5987.isNullOrBlank()) {
        val decoded = sanitizeDownloadName(Uri.decode(rfc5987))
        if (decoded.isNotEmpty() && decoded != "download.bin") {
          return decoded
        }
      }

      val plainMatch = Regex("""(?:^|;)\s*filename\s*=\s*(?:"([^"]*)"|([^;\s]+))""", RegexOption.IGNORE_CASE)
        .find(contentDisposition)
      val plainRaw = plainMatch?.groupValues?.getOrNull(1)?.takeIf { it.isNotEmpty() }
        ?: plainMatch?.groupValues?.getOrNull(2)?.takeIf { it.isNotEmpty() }
      if (!plainRaw.isNullOrBlank()) {
        val sanitized = sanitizeDownloadName(plainRaw)
        if (sanitized.isNotEmpty() && sanitized != "download.bin") {
          return sanitized
        }
      }
    }
    return sanitizeDownloadName(URLUtil.guessFileName(url, contentDisposition, mimeType))
  }

  private fun sanitizeDownloadName(raw: String): String {
    val leaf = raw.substringAfterLast('/').substringAfterLast('\\')
    val cleaned = leaf.map { ch ->
      if (ch.code < 0x20 || ch in charArrayOf('<', '>', ':', '"', '/', '\\', '|', '?', '*')) {
        '_'
      } else {
        ch
      }
    }.joinToString("").trim().trimEnd('.')
    return if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") "download.bin" else cleaned
  }

  private fun uniqueDownloadFile(dir: File, fileName: String): File {
    val initial = File(dir, fileName)
    if (!initial.exists()) return initial
    val dotIdx = fileName.lastIndexOf('.')
    val stem = if (dotIdx > 0) fileName.substring(0, dotIdx) else fileName
    val ext = if (dotIdx > 0) fileName.substring(dotIdx) else ""
    for (idx in 1..9999) {
      val candidate = File(dir, "$stem ($idx)$ext")
      if (!candidate.exists()) return candidate
    }
    return initial
  }
}
