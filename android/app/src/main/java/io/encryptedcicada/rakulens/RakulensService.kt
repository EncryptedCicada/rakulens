package io.encryptedcicada.rakulens

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.util.Log

/**
 * Foreground service owning the accessory connection. It opens the accessory, hands the file
 * descriptor to the Rust core, and stops when the accessory detaches or the core's session
 * ends.
 */
class RakulensService : Service() {
    companion object {
        private const val TAG = "rakulens"
        private const val CHANNEL_ID = "rakulens_connection"
        private const val NOTIFICATION_ID = 1
        /** How often we check whether the Rust session is still alive. */
        private const val WATCHDOG_INTERVAL_MS = 1000L

        fun start(context: Context, accessory: UsbAccessory?) {
            val intent = Intent(context, RakulensService::class.java)
                .putExtra(UsbManager.EXTRA_ACCESSORY, accessory)
            context.startForegroundService(intent)
        }
    }

    private val handler = Handler(Looper.getMainLooper())
    private var started = false

    /**
     * Held for the whole session. Without it the phone suspends once the screen turns off:
     * the Rust thread stops reading the accessory and the host's writes stall.
     * NOTE: A partial wake lock only keeps the CPU on; the screen can still turn off.
     */
    private var wakeLock: PowerManager.WakeLock? = null

    // TODO: [feature] Replace polling with a callback from the Rust core.
    private val watchdog = object : Runnable {
        override fun run() {
            if (Native.nativeIsRunning()) {
                handler.postDelayed(this, WATCHDOG_INTERVAL_MS)
            } else {
                shutdown("native session ended")
            }
        }
    }

    private val detachReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (intent.action == UsbManager.ACTION_USB_ACCESSORY_DETACHED) {
                shutdown("accessory detached")
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Rakulens connection", NotificationManager.IMPORTANCE_LOW)
        )
        val filter = IntentFilter(UsbManager.ACTION_USB_ACCESSORY_DETACHED)
        // System broadcasts still reach a non-exported receiver.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            registerReceiver(detachReceiver, filter, RECEIVER_NOT_EXPORTED)
        } else {
            registerReceiver(detachReceiver, filter)
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startInForeground()
        if (started) return START_NOT_STICKY

        val usbManager = getSystemService(UsbManager::class.java)
        val accessory = accessoryFrom(intent) ?: usbManager.accessoryList?.firstOrNull()
        if (accessory == null) {
            shutdown("no accessory attached")
            return START_NOT_STICKY
        }

        val pfd = usbManager.openAccessory(accessory)
        if (pfd == null) {
            shutdown("could not open accessory $accessory")
            return START_NOT_STICKY
        }

        // detachFd() hands ownership of the descriptor to the Rust core.
        started = Native.nativeStart(pfd.detachFd(), "${Build.MANUFACTURER} ${Build.MODEL}")
        if (!started) {
            shutdown("native session refused to start")
            return START_NOT_STICKY
        }
        acquireWakeLock()
        handler.postDelayed(watchdog, WATCHDOG_INTERVAL_MS)
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        Log.i(TAG, "Service destroyed.")
        releaseWakeLock()
        handler.removeCallbacks(watchdog)
        unregisterReceiver(detachReceiver)
        Native.nativeStop()
        super.onDestroy()
    }

    /** The user swiped the app away from recents. The service keeps running, but log it. */
    override fun onTaskRemoved(rootIntent: Intent?) {
        Log.i(TAG, "App task removed (swiped away); service keeps running.")
        super.onTaskRemoved(rootIntent)
    }

    /** Memory pressure is a common reason vendors kill background apps; log it. */
    override fun onTrimMemory(level: Int) {
        Log.w(TAG, "onTrimMemory(level=$level)")
        super.onTrimMemory(level)
    }

    private fun shutdown(reason: String) {
        Log.i(TAG, "Stopping service: $reason")
        releaseWakeLock()
        handler.removeCallbacks(watchdog)
        Native.nativeStop()
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun acquireWakeLock() {
        if (wakeLock?.isHeld == true) return
        wakeLock = getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "rakulens:session")
            .apply {
                setReferenceCounted(false)
                acquire()
            }
    }

    private fun releaseWakeLock() {
        wakeLock?.takeIf { it.isHeld }?.release()
        wakeLock = null
    }

    private fun startInForeground() {
        val notification = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("Rakulens")
            .setContentText("Connected to a Rakulens host")
            .setSmallIcon(android.R.drawable.ic_menu_camera)
            .setOngoing(true)
            .build()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            var types = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
            // NOTE: Only claim the camera type with the permission granted; Android 14+ throws
            // a SecurityException otherwise. Without it, streaming fails with PERMISSION_DENIED.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED
            ) {
                types = types or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
            }
            startForeground(NOTIFICATION_ID, notification, types)
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun accessoryFrom(intent: Intent?): UsbAccessory? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent?.getParcelableExtra(UsbManager.EXTRA_ACCESSORY, UsbAccessory::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent?.getParcelableExtra(UsbManager.EXTRA_ACCESSORY)
        }
}
