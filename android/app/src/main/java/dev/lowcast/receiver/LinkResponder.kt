package dev.lowcast.receiver

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.wifi.WifiManager
import android.os.SystemClock
import org.json.JSONObject
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetSocketAddress
import java.net.SocketException
import kotlin.concurrent.thread

/**
 * Answers the PC's link-check pings (UDP, same port number as the TCP stream port), so the
 * PC can show round-trip time, lost replies and this device's own Wi-Fi signal.
 * Request "LCP?" + 8-byte nonce; reply "LCP!" + nonce + status JSON.
 * See sender/src/protocol.rs. UDP keeps this away from the stream: a new TCP connection
 * would replace the running cast.
 */
class LinkResponder(context: Context, port: Int, private val busy: () -> Boolean) {
    private val app = context.applicationContext
    private val socket: DatagramSocket? = try {
        DatagramSocket(null).apply {
            reuseAddress = true
            bind(InetSocketAddress(port))
        }
    } catch (e: SocketException) {
        null // port taken: the PC just shows "no reply"
    }
    private var cached = ByteArray(0)
    private var cachedAt = 0L

    init {
        socket?.let { s -> thread(name = "lowcast-pong", isDaemon = true) { serve(s) } }
    }

    fun stop() {
        socket?.close()
    }

    private fun serve(s: DatagramSocket) {
        val buf = ByteArray(64)
        while (!s.isClosed) {
            val p = DatagramPacket(buf, buf.size)
            try {
                s.receive(p)
            } catch (e: Exception) {
                break
            }
            if (p.length != 12 || buf[0] != 'L'.code.toByte() || buf[1] != 'C'.code.toByte() ||
                buf[2] != 'P'.code.toByte() || buf[3] != '?'.code.toByte()
            ) continue
            // Reading Wi-Fi state is a binder call; refresh it at most every 2 s.
            val now = SystemClock.elapsedRealtime()
            if (now - cachedAt > 2000) {
                cached = status().toString().toByteArray()
                cachedAt = now
            }
            val reply = ByteArray(12 + cached.size)
            "LCP!".toByteArray().copyInto(reply)
            buf.copyInto(reply, 4, 4, 12)
            cached.copyInto(reply, 12)
            try {
                s.send(DatagramPacket(reply, reply.size, p.socketAddress))
            } catch (e: Exception) {
            }
        }
    }

    /** {"busy":bool,"net":"wifi"|"ethernet"|"unknown","wifi":{"signal_pct","rssi_dbm","link_mbps"}} */
    private fun status(): JSONObject {
        val j = JSONObject().put("busy", busy())
        val cm = app.getSystemService(Context.CONNECTIVITY_SERVICE) as ConnectivityManager
        val caps = cm.getNetworkCapabilities(cm.activeNetwork)
        when {
            caps == null -> j.put("net", "unknown")
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> j.put("net", "ethernet")
            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> {
                j.put("net", "wifi")
                val wm = app.getSystemService(Context.WIFI_SERVICE) as WifiManager
                // RSSI and link speed need only ACCESS_WIFI_STATE (the network name would
                // need location access, and the PC does not need it).
                @Suppress("DEPRECATION")
                val info = wm.connectionInfo
                if (info != null) {
                    val w = JSONObject()
                    val rssi = info.rssi
                    if (rssi in -126..-1) {
                        w.put("rssi_dbm", rssi)
                        w.put("signal_pct", (2 * (rssi + 100)).coerceIn(0, 100))
                    }
                    if (info.linkSpeed > 0) w.put("link_mbps", info.linkSpeed)
                    j.put("wifi", w)
                }
            }
            else -> j.put("net", "unknown")
        }
        return j
    }
}
