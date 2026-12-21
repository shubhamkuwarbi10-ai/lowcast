package dev.lowcast.receiver

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTimestamp
import android.media.AudioTrack
import android.os.Build
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.LockSupport
import kotlin.math.max
import kotlin.math.min

/**
 * Lines audio up with video.
 *
 * Both streams carry the PC's clock. For video we measure `local time shown − PC time`
 * and for audio `local time heard − PC time`. Each includes the same unknown offset
 * between the two clocks, so comparing them gives the true audio/video gap without
 * any clock synchronisation.
 */
class AvSync {
    /** Smoothed (local µs when a frame reaches the screen) − (PC µs). */
    @Volatile var videoOffsetUs = Long.MIN_VALUE

    /** Extra audio delay chosen by the user, e.g. for TV picture processing we cannot see. */
    @Volatile var userDelayMs = 0

    /** For the stats overlay: how long audio is currently held back to match the picture. */
    @Volatile var heldMs = 0

    fun reset() {
        videoOffsetUs = Long.MIN_VALUE
        heldMs = 0
    }

    fun onVideoShown(pcTsUs: Long, frameUs: Long) {
        // The frame is released now and appears at the next vsync: count one frame period.
        val off = System.nanoTime() / 1000 + frameUs - pcTsUs
        val cur = videoOffsetUs
        videoOffsetUs = if (cur == Long.MIN_VALUE) off else cur + (off - cur) / 16
    }
}

/**
 * Plays uncompressed PCM through a small, low-latency AudioTrack. Any delay needed for
 * lip sync is spent holding chunks in our own queue, not in a deep AudioTrack buffer,
 * so the output keeps the platform's fast path.
 */
class AudioPlayer(private val rate: Int, channels: Int, private val sync: AvSync, private val stats: Stats) {
    private class Chunk(val pcTsUs: Long, val pcm: ByteArray)

    private val queue = ArrayBlockingQueue<Chunk>(64) // ~640 ms of 10 ms chunks
    private val bytesPerFrame = 2 * channels
    private val track: AudioTrack
    private val ts = AudioTimestamp()
    private var written = 0L // frames handed to the track
    @Volatile private var running = true
    private val thread: Thread

    init {
        val mask = if (channels == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
        val minBuf = AudioTrack.getMinBufferSize(rate, mask, AudioFormat.ENCODING_PCM_16BIT)
        val builder = AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                    .build(),
            )
            .setAudioFormat(
                AudioFormat.Builder()
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .setSampleRate(rate)
                    .setChannelMask(mask)
                    .build(),
            )
            // ~40 ms of room: enough to ride over scheduling jitter, small enough for the fast path.
            .setBufferSizeInBytes(max(minBuf, rate / 25 * bytesPerFrame))
            .setTransferMode(AudioTrack.MODE_STREAM)
        if (Build.VERSION.SDK_INT >= 26) builder.setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
        track = builder.build()
        track.play()
        thread = Thread(::run, "lowcast-audio").apply {
            priority = Thread.MAX_PRIORITY
            start()
        }
    }

    /** Network thread. Never blocks: if playback is stuck, the oldest audio is thrown away. */
    fun enqueue(pcTsUs: Long, pcm: ByteArray) {
        val c = Chunk(pcTsUs, pcm)
        while (!queue.offer(c)) {
            queue.poll()
            stats.audioDropped.incrementAndGet()
        }
    }

    private fun run() {
        try {
            while (running) {
                val c = queue.poll(100, TimeUnit.MILLISECONDS) ?: continue
                val off = sync.videoOffsetUs
                if (off != Long.MIN_VALUE) {
                    // When the matching picture will be on screen, in local time.
                    val due = c.pcTsUs + off + sync.userDelayMs * 1000L
                    sync.heldMs = max(0L, (due - nextPlayUs()) / 1000).toInt()
                    while (running) {
                        val early = due - nextPlayUs()
                        if (early <= 2_000) break
                        LockSupport.parkNanos(min(early, 20_000L) * 1000)
                    }
                    // Far behind the picture with audio piling up in the track: skip to catch up.
                    // (Lateness caused by the output itself, e.g. Bluetooth, cannot be fixed by
                    // skipping, which is why the pending-audio check is there.)
                    if (nextPlayUs() - due > 50_000 && pendingUs() > 60_000) {
                        stats.audioDropped.incrementAndGet()
                        continue
                    }
                }
                write(c.pcm)
            }
        } catch (e: IllegalStateException) {
            // track released during shutdown
        }
    }

    private fun write(pcm: ByteArray) {
        var off = 0
        while (off < pcm.size && running) {
            val n = track.write(pcm, off, pcm.size - off)
            if (n <= 0) break
            off += n
        }
        written += off / bytesPerFrame
    }

    /** Audio already in the track that has not been played yet. */
    private fun pendingUs(): Long {
        val head = track.playbackHeadPosition.toLong() and 0xffffffffL
        return max(0L, written - head) * 1_000_000 / rate
    }

    /** Local time at which audio written now would be heard. */
    private fun nextPlayUs(): Long {
        val now = System.nanoTime() / 1000
        // AudioTimestamp includes the output's own latency (mixer, DAC, often Bluetooth).
        if (track.getTimestamp(ts) && now - ts.nanoTime / 1000 in 0L..500_000L) {
            val pending = written - ts.framePosition
            if (pending > 0) return ts.nanoTime / 1000 + pending * 1_000_000 / rate
        }
        return now + pendingUs()
    }

    fun release() {
        running = false
        thread.join(300)
        try {
            track.pause()
            track.flush()
        } catch (e: IllegalStateException) {
        }
        track.release()
    }
}
