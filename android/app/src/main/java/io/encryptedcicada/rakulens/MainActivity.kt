package io.encryptedcicada.rakulens

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.hardware.usb.UsbAccessory
import android.hardware.usb.UsbManager
import android.os.Build
import android.os.Bundle
import android.widget.TextView

/**
 * Entry point. Android starts it when a Rakulens host attaches (USB_ACCESSORY_ATTACHED);
 * it hands the accessory to [RakulensService], which keeps running in the foreground.
 *
 * NOTE: The service must be started from here, while the app is visible. Android 14+
 * refuses to start certain foreground services from the background.
 */
class MainActivity : Activity() {
    private companion object {
        const val CAMERA_PERMISSION_REQUEST = 1
    }

    private lateinit var status: TextView

    /** Accessory waiting for the camera permission answer before the service starts. */
    private var pendingAccessory: UsbAccessory? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        status = TextView(this).apply {
            setPadding(48, 96, 48, 48)
            textSize = 18f
        }
        setContentView(status)
        handleIntent(intent)
    }

    // launchMode="singleTask": a re-attach while we're open arrives here.
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIntent(intent)
    }

    private fun handleIntent(intent: Intent) {
        if (intent.action == UsbManager.ACTION_USB_ACCESSORY_ATTACHED) {
            val accessory = accessoryFrom(intent)
            if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                startConnection(accessory)
            } else {
                // Ask once; the connection starts whatever the answer (onRequestPermissionsResult).
                pendingAccessory = accessory
                status.text = "Rakulens\n\nRakulens needs camera access to stream to the host."
                requestPermissions(arrayOf(Manifest.permission.CAMERA), CAMERA_PERMISSION_REQUEST)
            }
        } else {
            status.text = "Rakulens\n\nConnect this phone over USB to a computer running " +
                "the rakulens host and select it there."
        }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode != CAMERA_PERMISSION_REQUEST) return
        // Start even when denied: the host still sees the phone and its cameras, it just
        // can't stream until the permission is granted in the system settings.
        startConnection(pendingAccessory)
        pendingAccessory = null
    }

    private fun startConnection(accessory: UsbAccessory?) {
        RakulensService.start(this, accessory)
        val cameraNote =
            if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) ""
            else "\n\nCamera access was denied; enable it in the app settings to stream."
        status.text = "Rakulens\n\nConnected to a Rakulens host. " +
            "The connection keeps running in the background." + cameraNote
    }

    private fun accessoryFrom(intent: Intent): UsbAccessory? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY, UsbAccessory::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY)
        }
}
