package dev.lowcast.receiver

import android.media.MediaFormat
import android.view.Surface
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.EOFException
import java.io.IOException
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import kotlin.concurrent.thread

/** Protocol constants; see sender/src/protocol.rs for the full description. */
object Proto {
    const val VERSION = 1
    const val DEFAULT_PORT = 47800
    const val SERVICE_TYPE = "_lowcast._tcp"
    const val FLAG_CONFIG = 1
    const val FLAG_AUDIO = 4
    const val MAX_FRAME = 16 * 1024 * 1024
}

data class StartInfo(
    val codec: String,
    val w: Int,
    val h: Int,
    val fps: Int,
    val sender: String,
    val encoder: String,
    /** e.g. "48 kHz stereo", or null when the PC sends no audio. */
    val audio: String?,
)

/** Accepts one sender at a time; a new connection replaces the current one. */
class StreamServer(private val ui: Ui, private val sync: AvSync) {
    interface Ui {
        fun hello(): JSONObject
        fun awaitSurface(timeoutMs: Long): Surface?
        fun onStreamStart(start: StartInfo)
        fun onStreamEnd(reason: String)
    }

    val stats = Stats()
    var port = 0
        private set
    /** A PC is casting right now (reported in link-check replies). */
    @Volatile var streaming = false
        private set
    private var server: ServerSocket? = null
    private val lock = Any()
    private var session: Thread? = null
    private var sessionSocket: Socket? = null

    fun start(): Int {
        val ss = try {
            ServerSocket().apply {
                reuseAddress = true
                bind(InetSocketAddress(Proto.DEFAULT_PORT))
            }
        } catch (e: IOException) {
            ServerSocket(0) // default port taken: any port works, discovery advertises it
        }
        server = ss
        port = ss.localPort
        thread(name = "lowcast-accept") { acceptLoop(ss) }
        return port
    }

    fun stop() {
        try {
            server?.close()
        } catch (e: IOException) {
        }
        closeSession()
    }

    private fun acceptLoop(ss: ServerSocket) {
        while (!ss.isClosed) {
            val s = try {
                ss.accept()
            } catch (e: IOException) {
                break
            }
            // Replacing (instead of rejecting) keeps reconnects instant even when the old
            // connection is half-dead, e.g. the PC slept without closing it.
            synchronized(lock) {
                closeSessionLocked()
                sessionSocket = s
                session = thread(name = "lowcast-session") { runSession(s) }
            }
        }
    }

    private fun closeSession() = synchronized(lock) { closeSessionLocked() }

    private fun closeSessionLocked() {
        try {
            sessionSocket?.close()
        } catch (e: IOException) {
        }
        // Wait so the old decoder lets go of the Surface before a new one attaches.
        session?.join(3000)
        session = null
        sessionSocket = null
    }

    private fun runSession(s: Socket) {
        var decoder: VideoDecoder? = null
        var player: AudioPlayer? = null
        var reason = "disconnected"
        try {
            s.tcpNoDelay = true
            val out = s.getOutputStream()
            out.write((ui.hello().toString() + "\n").toByteArray())
            out.flush()

            val input = DataInputStream(BufferedInputStream(s.getInputStream(), 1 shl 16))
            val j = JSONObject(readLine(input))
            if (j.optInt("proto") != Proto.VERSION) throw IOException("PC uses a different protocol version")
            val start = StartInfo(
                codec = j.getString("codec"),
                w = j.getInt("w"),
                h = j.getInt("h"),
                fps = j.optInt("fps", 60),
                sender = j.optString("sender", "PC"),
                encoder = j.optString("encoder", "?"),
                audio = j.optJSONObject("audio")?.let {
                    "${it.getInt("rate") / 1000.0} kHz " + if (it.getInt("channels") == 1) "mono" else "stereo"
                },
            )
            val mime = if (start.codec == "hevc") MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
            streaming = true
            ui.onStreamStart(start)
            val surface = ui.awaitSurface(5000) ?: throw IOException("no display surface")
            sync.reset()
            val dec = VideoDecoder(mime, start.w, start.h, start.fps, surface, stats, sync)
            decoder = dec
            val audio = j.optJSONObject("audio")
            if (audio != null && audio.optString("format") == "s16le") {
                player = AudioPlayer(audio.getInt("rate"), audio.getInt("channels"), sync, stats)
            }
            val ap = player

            var buf = ByteArray(1 shl 20)
            while (true) {
                val len = input.readInt()
                val flags = input.readUnsignedByte()
                val pcTs = input.readLong() // PC clock: only differences are meaningful here
                if (len < 0 || len > Proto.MAX_FRAME) throw IOException("corrupt stream (frame length $len)")
                if (len > buf.size) buf = ByteArray(len + len / 2)
                input.readFully(buf, 0, len)
                if (flags and Proto.FLAG_AUDIO != 0) {
                    stats.audioBytes.addAndGet(len.toLong())
                    ap?.enqueue(pcTs, buf.copyOf(len))
                    continue
                }
                stats.bytes.addAndGet(len.toLong())
                dec.queue(buf, len, flags and Proto.FLAG_CONFIG != 0, pcTs)
            }
        } catch (e: EOFException) {
            reason = "the PC stopped casting"
        } catch (e: Exception) {
            reason = e.message ?: e.javaClass.simpleName
        } finally {
            streaming = false
            player?.release()
            decoder?.release()
            try {
                s.close()
            } catch (e: IOException) {
            }
            ui.onStreamEnd(reason)
        }
    }

    private fun readLine(input: DataInputStream): String {
        val bytes = ByteArrayOutputStream()
        while (true) {
            val b = input.read()
            if (b < 0) throw EOFException()
            if (b == '\n'.code) break
            bytes.write(b)
            if (bytes.size() > 65536) throw IOException("handshake too long")
        }
        return bytes.toString("UTF-8")
    }
}
