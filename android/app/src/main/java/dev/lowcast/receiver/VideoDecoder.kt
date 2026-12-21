package dev.lowcast.receiver

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.view.Surface
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.max

class Stats {
    val rendered = AtomicLong()
    val skipped = AtomicLong()
    val bytes = AtomicLong()
    val decodeNs = AtomicLong()
    val decoded = AtomicLong()
    val audioBytes = AtomicLong()
    val audioDropped = AtomicLong()
}

/**
 * Hardware decode straight onto a SurfaceView's surface (no copies, no GL pass).
 * Input is fed from the network thread; a separate thread releases output frames
 * to the display the moment they are ready.
 */
class VideoDecoder(
    mime: String,
    width: Int,
    height: Int,
    fps: Int,
    surface: Surface,
    private val stats: Stats,
    private val sync: AvSync,
) {
    private val codec: MediaCodec
    val name: String
    @Volatile private var running = true
    private var frameNo = 0L
    private val enqueuedAt = LongArray(256)
    private val pcTimestamp = LongArray(256)
    private val frameUs = 1_000_000L / fps.coerceAtLeast(1)
    private val renderThread: Thread

    init {
        val info = Capabilities.findDecoder(mime)
        codec = if (info != null) MediaCodec.createByCodecName(info.name) else MediaCodec.createDecoderByType(mime)
        name = codec.name
        val n = name.lowercase()
        val format = MediaFormat.createVideoFormat(mime, width, height).apply {
            // Sender VBV is ~2 frames, so even an IDR frame stays far below this.
            setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, max(width * height / 2, 2 shl 20))
            if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            if (Build.VERSION.SDK_INT >= 23) setInteger(MediaFormat.KEY_PRIORITY, 0) // real-time
            // Vendor switches for decoders that predate KEY_LOW_LATENCY.
            if ("qcom" in n || "qti" in n) setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
            if ("rtk" in n || "realtek" in n) setInteger("vendor.rtc-ext-dec-low-latency.enable", 1)
            if ("exynos" in n) setInteger("vendor.low-latency.enable", 1)
        }
        codec.configure(format, surface, null, 0)
        codec.start()
        renderThread = Thread(::renderLoop, "lowcast-render").apply {
            priority = Thread.MAX_PRIORITY
            start()
        }
    }

    /** Called by the network thread. Blocks while the decoder is full (back-pressure to TCP). */
    fun queue(data: ByteArray, len: Int, config: Boolean, pcTsUs: Long) {
        var idx: Int
        do {
            if (!running) return
            idx = codec.dequeueInputBuffer(10_000)
        } while (idx < 0)
        val buf = codec.getInputBuffer(idx)!!
        buf.clear()
        buf.put(data, 0, len)
        val pts = frameNo++
        if (!config) {
            enqueuedAt[(pts and 255).toInt()] = System.nanoTime()
            pcTimestamp[(pts and 255).toInt()] = pcTsUs
        }
        codec.queueInputBuffer(idx, 0, len, pts, if (config) MediaCodec.BUFFER_FLAG_CODEC_CONFIG else 0)
    }

    private fun renderLoop() {
        var info = MediaCodec.BufferInfo()
        var spare = MediaCodec.BufferInfo()
        try {
            while (running) {
                var idx = codec.dequeueOutputBuffer(info, 10_000)
                if (idx < 0) continue // try-again / format-changed
                // If newer frames are already decoded, show only the newest: a late frame
                // shown on time is worse than a skipped one for latency.
                while (true) {
                    val next = codec.dequeueOutputBuffer(spare, 0)
                    if (next < 0) break
                    codec.releaseOutputBuffer(idx, false)
                    stats.skipped.incrementAndGet()
                    idx = next
                    val t = info; info = spare; spare = t
                }
                val slot = (info.presentationTimeUs and 255).toInt()
                val t0 = enqueuedAt[slot]
                if (t0 != 0L) {
                    stats.decodeNs.addAndGet(System.nanoTime() - t0)
                    stats.decoded.incrementAndGet()
                }
                codec.releaseOutputBuffer(idx, true)
                sync.onVideoShown(pcTimestamp[slot], frameUs)
                stats.rendered.incrementAndGet()
            }
        } catch (e: IllegalStateException) {
            // codec stopped while shutting down
        }
    }

    fun release() {
        running = false
        renderThread.join(500)
        try {
            codec.stop()
        } catch (e: IllegalStateException) {
        }
        codec.release()
    }
}
