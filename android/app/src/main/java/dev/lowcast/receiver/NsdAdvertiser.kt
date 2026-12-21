package dev.lowcast.receiver

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.util.Log

/** Announces this receiver over mDNS/DNS-SD so the PC finds it with no IP typing. */
class NsdAdvertiser(context: Context) {
    private val nsd = context.getSystemService(Context.NSD_SERVICE) as NsdManager
    private var listener: NsdManager.RegistrationListener? = null

    fun register(name: String, port: Int, attrs: Map<String, String>) {
        unregister()
        val info = NsdServiceInfo().apply {
            serviceName = name
            serviceType = Proto.SERVICE_TYPE
            setPort(port)
            attrs.forEach { (k, v) -> setAttribute(k, v) }
        }
        val l = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(info: NsdServiceInfo) {
                Log.i(TAG, "advertised as '${info.serviceName}' on port $port")
            }
            override fun onRegistrationFailed(info: NsdServiceInfo, errorCode: Int) {
                Log.w(TAG, "mDNS registration failed ($errorCode); connect by IP instead")
            }
            override fun onServiceUnregistered(info: NsdServiceInfo) {}
            override fun onUnregistrationFailed(info: NsdServiceInfo, errorCode: Int) {}
        }
        listener = l
        nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, l)
    }

    fun unregister() {
        listener?.let {
            try {
                nsd.unregisterService(it)
            } catch (e: IllegalArgumentException) {
            }
        }
        listener = null
    }

    private companion object {
        const val TAG = "LowCast"
    }
}
