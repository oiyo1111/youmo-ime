package j3.voicekey

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import kotlin.concurrent.thread

enum class VkChannel(val id: String, val title: String, val offline: Boolean = false) {
    Doubao("doubao", "豆包输入法"),
    Wetype("wetype", "微信输入法"),
    Qwen("qwen", "千问输入法"),
    Baidu("baidu", "百度输入法"),
    Sogou("sogou", "搜狗输入法"),
    Iflytek("iflytek", "讯飞输入法"),
    Chatterfly("chatterfly", "Chatterfly"),
    WetypeOffline("wetypeoffline", "微信离线（本机）", true);

    companion object {
        fun of(id: String?) = entries.firstOrNull { it.id == id } ?: Doubao
    }
}

object VoiceKeyPrefs {
    private const val PREF_NAME = "voicekey_prefs"
    @Volatile private var inited = false
    @Volatile var downloading = false
    @Volatile var progressText: String? = null
    @Volatile var lastError: String? = null

    fun ensureInit(ctx: Context) {
        if (inited) return
        synchronized(this) {
            if (inited) return
            val dir = File(ctx.applicationContext.filesDir, "voicekey").apply { mkdirs() }
            Native.init(dir.absolutePath)
            inited = true
        }
    }

    private fun prefs(ctx: Context) = ctx.applicationContext.getSharedPreferences(PREF_NAME, Context.MODE_PRIVATE)
    fun isEnabled(ctx: Context) = prefs(ctx).getBoolean("vk_enabled", true)
    fun setEnabled(ctx: Context, v: Boolean) = prefs(ctx).edit().putBoolean("vk_enabled", v).apply()
    fun getChannel(ctx: Context) = VkChannel.of(prefs(ctx).getString("vk_channel", VkChannel.Doubao.id))
    fun setChannel(ctx: Context, c: VkChannel) = prefs(ctx).edit().putString("vk_channel", c.id).apply()
    fun isWtOfflineReady(ctx: Context): Boolean { ensureInit(ctx); return Native.wtofflineReady() }

    fun downloadWtOffline(ctx: Context, onUpdate: () -> Unit) {
        ensureInit(ctx)
        if (downloading || Native.wtofflineReady()) return
        downloading = true; lastError = null; progressText = "准备下载..."
        val main = Handler(Looper.getMainLooper()); main.post(onUpdate)
        thread(name = "vk-wtoffline-dl") {
            val part = File(ctx.applicationContext.filesDir, "wtoffline.part")
            try {
                val (url, sizeStr, md5) = Native.wtofflineInfo().trim().split("\n")
                val conn = (URL(url).openConnection() as HttpURLConnection).apply { connectTimeout = 15_000; readTimeout = 30_000 }
                if (conn.responseCode != 200) error("HTTP ${conn.responseCode}")
                val md = MessageDigest.getInstance("MD5")
                val total = sizeStr.toLongOrNull()?.coerceAtLeast(1L) ?: 100_000_000L
                var n = 0L; var last = 0L
                conn.inputStream.use { inp -> part.outputStream().use { out ->
                    val buf = ByteArray(1 shl 16)
                    while (true) {
                        val k = inp.read(buf); if (k < 0) break
                        out.write(buf, 0, k); md.update(buf, 0, k); n += k
                        val now = SystemClock.elapsedRealtime()
                        if (now - last > 250) { last = now; progressText = "正在下载模型 (${(n * 100 / total).coerceAtMost(98)}%)..."; main.post(onUpdate) }
                    }
                } }
                if (!md.digest().joinToString("") { "%02x".format(it) }.equals(md5.trim(), true)) error("MD5 校验失败")
                progressText = "正在解压模型..."; main.post(onUpdate)
                Native.wtofflineUnpack(part.absolutePath)?.let { error(it) }
                progressText = null
            } catch (e: Throwable) {
                lastError = e.message ?: "下载失败"; progressText = null
            } finally {
                part.delete(); downloading = false; main.post(onUpdate)
            }
        }
    }
}
