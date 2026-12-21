package dev.lowcast.receiver

import android.app.Activity
import android.graphics.Point
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.view.Display
import org.json.JSONArray
import org.json.JSONObject
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

data class DisplayInfo(val w: Int, val h: Int, val fps: Int)

/** What this device can show and decode; sent to the PC so it can match it exactly. */
object Capabilities {
    private val CODECS = listOf(
        "h264" to MediaFormat.MIMETYPE_VIDEO_AVC,
        "hevc" to MediaFormat.MIMETYPE_VIDEO_HEVC,
    )

    fun display(activity: Activity): DisplayInfo {
        val d: Display = if (Build.VERSION.SDK_INT >= 30) {
            activity.display!!
        } else {
            @Suppress("DEPRECATION") activity.windowManager.defaultDisplay
        }
        val (w, h) = if (Build.VERSION.SDK_INT >= 23) {
            // Physical panel size: many 4K TVs draw their UI at 1080p but show video at 4K.
            d.mode.physicalWidth to d.mode.physicalHeight
        } else {
            val p = Point()
            @Suppress("DEPRECATION") d.getRealSize(p)
            p.x to p.y
        }
        // Always report landscape: the app is locked to landscape, like a PC screen.
        return DisplayInfo(max(w, h), min(w, h), d.refreshRate.roundToInt().coerceIn(24, 240))
    }

    private fun isHardware(info: MediaCodecInfo): Boolean =
        if (Build.VERSION.SDK_INT >= 29) {
            info.isHardwareAccelerated
        } else {
            val n = info.name.lowercase()
            !n.startsWith("omx.google.") && !n.startsWith("c2.android.")
        }

    private fun hasLowLatency(info: MediaCodecInfo, mime: String): Boolean =
        Build.VERSION.SDK_INT >= 30 &&
            info.getCapabilitiesForType(mime)
                .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)

    /** Hardware decoder for [mime], preferring one that advertises a low-latency mode. */
    fun findDecoder(mime: String): MediaCodecInfo? {
        val usable = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { info ->
            !info.isEncoder &&
                !info.name.endsWith(".secure") && // DRM-only variants
                info.supportedTypes.any { it.equals(mime, ignoreCase = true) }
        }
        val pool = usable.filter(::isHardware).ifEmpty { usable }
        return pool.firstOrNull { hasLowLatency(it, mime) } ?: pool.firstOrNull()
    }

    /**
     * Sizes/rates the hardware decoders accept, from the panel size downwards.
     * TV chips often decode 4K60 HEVC but only 4K30 H.264; the PC uses this list to pick.
     */
    fun modes(display: DisplayInfo): JSONArray {
        val out = JSONArray()
        val aspect = display.w.toDouble() / display.h
        val sizes = LinkedHashSet<Pair<Int, Int>>()
        sizes += (display.w and 1.inv()) to (display.h and 1.inv())
        for (h in intArrayOf(2160, 1440, 1080, 720)) {
            if (h < display.h) sizes += ((h * aspect / 2).toInt() * 2) to h
        }
        val rates = listOf(display.fps, 60, 30).distinct().sortedDescending()
        for ((name, mime) in CODECS) {
            val info = findDecoder(mime) ?: continue
            val vc = info.getCapabilitiesForType(mime).videoCapabilities ?: continue
            for ((w, h) in sizes) {
                if (!vc.isSizeSupported(w, h)) continue
                val fps = rates.firstOrNull { vc.areSizeAndRateSupported(w, h, it.toDouble()) } ?: continue
                out.put(JSONObject().put("codec", name).put("w", w).put("h", h).put("fps", fps))
            }
        }
        return out
    }
}
