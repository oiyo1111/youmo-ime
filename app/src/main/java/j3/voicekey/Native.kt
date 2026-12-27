package j3.voicekey

object Native {
    const val PARTIAL = 0
    const val FINAL = 1
    const val ERROR = 2
    const val RECONNECT = 3

    init {
        System.loadLibrary("voicekey")
    }

    fun interface Listener {
        fun onEvent(kind: Int, text: String)
    }

    external fun init(dataDir: String)
    external fun start(engine: String, sampleRate: Int, listener: Listener): Long
    external fun push(handle: Long, pcm: FloatArray, n: Int)
    external fun finish(handle: Long)
    external fun free(handle: Long)
    external fun prewarm(engine: String)
    external fun wtofflineReady(): Boolean
    external fun wtofflineUnpack(apk: String): String?
    external fun wtofflineInfo(): String
    external fun jevCheck(config: String): String?
    external fun jevPick(config: String, texts: Array<String>, listener: Listener)
    external fun jevTest(config: String, listener: Listener)
}
