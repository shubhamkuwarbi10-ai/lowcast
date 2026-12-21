package dev.lowcast.receiver

import android.app.Activity
import android.app.UiModeManager
import android.content.Context
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Color
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.view.Gravity
import android.view.KeyEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.ViewGroup.LayoutParams.WRAP_CONTENT
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.net.NetworkInterface
import java.util.Locale
import kotlin.math.min
import kotlin.math.roundToInt

class MainActivity : Activity(), SurfaceHolder.Callback, StreamServer.Ui {
    private lateinit var root: FrameLayout
    private lateinit var surfaceView: SurfaceView
    private lateinit var idle: TextView
    private lateinit var hud: TextView
    private val main = Handler(Looper.getMainLooper())

    private val surfaceLock = Object()
    private var surface: Surface? = null // guarded by surfaceLock

    private var server: StreamServer? = null
    private var nsd: NsdAdvertiser? = null
    private var link: LinkResponder? = null
    private var wifiLock: WifiManager.WifiLock? = null
    @Volatile private var panel: DisplayInfo = DisplayInfo(1920, 1080, 60)
    private var modes: JSONArray? = null
    private var video: StartInfo? = null
    private var hudOn = false
    private var deviceName = "Android"
    private val sync = AvSync()
    private lateinit var prefs: SharedPreferences

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

        root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        // SurfaceView (not TextureView): frames go to a hardware overlay plane without a
        // GPU composition pass, which saves a frame of latency on most devices.
        surfaceView = SurfaceView(this)
        root.addView(surfaceView, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT, Gravity.CENTER))
        idle = TextView(this).apply {
            setTextColor(Color.WHITE)
            setBackgroundColor(Color.BLACK)
            textSize = 20f
            gravity = Gravity.CENTER
            setLineSpacing(0f, 1.3f)
        }
        root.addView(idle, FrameLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
        hud = TextView(this).apply {
            setTextColor(Color.WHITE)
            setBackgroundColor(0x99000000.toInt())
            textSize = 13f
            setPadding(24, 12, 24, 12)
            visibility = View.GONE
        }
        root.addView(hud, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, Gravity.TOP or Gravity.START))
        setContentView(root)

        surfaceView.holder.addCallback(this)
        root.setOnClickListener { toggleHud() }
        root.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> layoutVideo() }
        prefs = getSharedPreferences("lowcast", Context.MODE_PRIVATE)
        sync.userDelayMs = prefs.getInt("audioDelayMs", 0)
        deviceName = Settings.Global.getString(contentResolver, "device_name")?.takeIf { it.isNotBlank() } ?: Build.MODEL
    }

    override fun onStart() {
        super.onStart()
        hideSystemUi()
        panel = Capabilities.display(this)
        modes = null

        // Wi-Fi power saving batches packets for up to ~100 ms; turn it off while we are open.
        val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        @Suppress("DEPRECATION")
        val mode = if (Build.VERSION.SDK_INT >= 29) WifiManager.WIFI_MODE_FULL_LOW_LATENCY else WifiManager.WIFI_MODE_FULL_HIGH_PERF
        wifiLock = wm.createWifiLock(mode, "lowcast").apply {
            setReferenceCounted(false)
            acquire()
        }

        val srv = StreamServer(this, sync)
        server = srv
        val port = srv.start()
        link = LinkResponder(this, port) { srv.streaming }
        nsd = NsdAdvertiser(this).also {
            it.register(
                deviceName,
                port,
                mapOf(
                    "w" to "${panel.w}",
                    "h" to "${panel.h}",
                    "fps" to "${panel.fps}",
                    "v" to "${Proto.VERSION}",
                    "kind" to deviceKind(), // shown in the PC's receiver list
                ),
            )
        }
        showIdle(null)
        main.post(hudTick)
    }

    override fun onStop() {
        main.removeCallbacks(hudTick)
        nsd?.unregister()
        nsd = null
        link?.stop()
        link = null
        server?.stop()
        server = null
        wifiLock?.release()
        wifiLock = null
        super.onStop()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) hideSystemUi()
    }

    private fun deviceKind(): String {
        val ui = getSystemService(Context.UI_MODE_SERVICE) as UiModeManager
        return when {
            ui.currentModeType == Configuration.UI_MODE_TYPE_TELEVISION ||
                packageManager.hasSystemFeature(PackageManager.FEATURE_LEANBACK) -> "tv"
            resources.configuration.smallestScreenWidthDp >= 600 -> "tablet"
            else -> "phone"
        }
    }

    @Suppress("DEPRECATION")
    private fun hideSystemUi() {
        window.decorView.systemUiVisibility = (
            View.SYSTEM_UI_FLAG_FULLSCREEN or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION or View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
            )
    }

    // ---- StreamServer.Ui (called from network threads) ----

    override fun hello(): JSONObject {
        val m = modes ?: Capabilities.modes(panel).also { modes = it }
        return JSONObject()
            .put("proto", Proto.VERSION)
            .put("name", deviceName)
            .put("display", JSONObject().put("w", panel.w).put("h", panel.h).put("fps", panel.fps))
            .put("modes", m)
            .put("audio", true)
    }

    override fun awaitSurface(timeoutMs: Long): Surface? {
        val deadline = SystemClock.uptimeMillis() + timeoutMs
        synchronized(surfaceLock) {
            while (surface == null) {
                val left = deadline - SystemClock.uptimeMillis()
                if (left <= 0) return null
                surfaceLock.wait(left)
            }
            return surface
        }
    }

    override fun onStreamStart(start: StartInfo) {
        main.post {
            video = start
            // Decoder output buffers are exactly the stream size; the display hardware
            // scales the layer to the view, so no extra scaling pass happens in software.
            surfaceView.holder.setFixedSize(start.w, start.h)
            layoutVideo()
            idle.visibility = View.GONE
            hud.visibility = if (hudOn) View.VISIBLE else View.GONE
            hud.text = "${start.w}×${start.h} ${start.codec.uppercase()} from ${start.sender}"
            if (start.audio == null) hud.append("\nno audio from the PC")
        }
    }

    override fun onStreamEnd(reason: String) {
        main.post {
            video = null
            showIdle(reason)
        }
    }

    // ---- SurfaceHolder.Callback ----

    override fun surfaceCreated(holder: SurfaceHolder) {
        synchronized(surfaceLock) {
            surface = holder.surface
            surfaceLock.notifyAll()
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        synchronized(surfaceLock) { surface = null }
    }

    // ---- UI ----

    /** Letterbox: keep the PC's aspect ratio, as large as the screen allows. */
    private fun layoutVideo() {
        val v = video
        val (cw, ch) = root.width to root.height
        if (cw == 0 || ch == 0) return
        val lp = surfaceView.layoutParams as FrameLayout.LayoutParams
        val (w, h) = if (v == null) {
            MATCH_PARENT to MATCH_PARENT
        } else {
            val s = min(cw.toFloat() / v.w, ch.toFloat() / v.h)
            (v.w * s).roundToInt() to (v.h * s).roundToInt()
        }
        if (lp.width != w || lp.height != h) {
            lp.width = w
            lp.height = h
            lp.gravity = Gravity.CENTER
            surfaceView.layoutParams = lp
        }
    }

    private fun showIdle(lastSession: String?) {
        layoutVideo()
        hud.visibility = View.GONE
        idle.visibility = View.VISIBLE
        val port = server?.port ?: Proto.DEFAULT_PORT
        idle.text = buildString {
            append("LowCast\n\n")
            append("“$deviceName” is ready  ·  ${panel.w}×${panel.h} @ ${panel.fps} Hz\n\n")
            append("On your PC (same network) run:   lowcast\n")
            append("If it is not found:   lowcast cast --to ${localIp()}:$port\n")
            append("\nWhile casting: OK / tap shows stats, ◀ ▶ adjusts audio delay.")
            if (lastSession != null) append("\n\nLast session ended: $lastSession")
        }
    }

    private fun toggleHud() {
        if (video == null) return
        hudOn = !hudOn
        hud.visibility = if (hudOn) View.VISIBLE else View.GONE
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        when (keyCode) {
            KeyEvent.KEYCODE_DPAD_CENTER, KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_INFO, KeyEvent.KEYCODE_MENU -> {
                toggleHud()
                return true
            }
            KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_DPAD_RIGHT -> if (video != null) {
                // For TVs whose picture processing delays video beyond what we can measure.
                val step = if (keyCode == KeyEvent.KEYCODE_DPAD_RIGHT) 10 else -10
                sync.userDelayMs = (sync.userDelayMs + step).coerceIn(0, 500)
                prefs.edit().putInt("audioDelayMs", sync.userDelayMs).apply()
                hudOn = true
                hud.visibility = View.VISIBLE
                updateHud()
                return true
            }
        }
        return super.onKeyDown(keyCode, event)
    }

    private var last = LongArray(7)
    private var lastAt = 0L
    private val hudTick = object : Runnable {
        override fun run() {
            updateHud()
            main.postDelayed(this, 1000)
        }
    }

    private fun updateHud() {
        val s = server?.stats ?: return
        val now = SystemClock.elapsedRealtime()
        val cur = longArrayOf(
            s.rendered.get(), s.skipped.get(), s.bytes.get(), s.decodeNs.get(), s.decoded.get(),
            s.audioBytes.get(), s.audioDropped.get(),
        )
        val dt = (now - lastAt) / 1000.0
        val v = video
        if (v != null && lastAt != 0L && dt > 0) {
            val fps = (cur[0] - last[0]) / dt
            val mbps = (cur[2] - last[2]) * 8 / dt / 1e6
            val n = cur[4] - last[4]
            val decodeMs = if (n > 0) (cur[3] - last[3]) / n / 1e6 else 0.0
            hud.text = String.format(
                Locale.US,
                "%d×%d %s from %s (%s)\n%.0f fps   %.1f Mbit/s   decode %.1f ms   skipped %d",
                v.w, v.h, v.codec.uppercase(), v.sender, v.encoder, fps, mbps, decodeMs, cur[1] - last[1],
            )
            hud.append(
                if (v.audio == null) {
                    "\nno audio from the PC"
                } else {
                    String.format(
                        Locale.US,
                        "\naudio %s %.1f Mbit/s   held %d ms for lip sync   +%d ms manual (◀ ▶)   dropped %d",
                        v.audio, (cur[5] - last[5]) * 8 / dt / 1e6, sync.heldMs, sync.userDelayMs, cur[6] - last[6],
                    )
                },
            )
        }
        last = cur
        lastAt = now
    }

    private fun localIp(): String = try {
        NetworkInterface.getNetworkInterfaces().toList()
            .filter { it.isUp && !it.isLoopback }
            .flatMap { it.inetAddresses.toList() }
            .firstOrNull { it is Inet4Address && it.isSiteLocalAddress }
            ?.hostAddress ?: "<this device's IP>"
    } catch (e: Exception) {
        "<this device's IP>"
    }
}
