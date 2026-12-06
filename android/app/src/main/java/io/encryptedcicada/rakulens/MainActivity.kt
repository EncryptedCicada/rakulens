package io.encryptedcicada.rakulens

import android.app.Activity
import android.content.Intent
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
    private lateinit var status: TextView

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
            RakulensService.start(this, accessoryFrom(intent))
            status.text = "Rakulens\n\nConnected to a Rakulens host. " +
                "The connection keeps running in the background."
        } else {
            status.text = "Rakulens\n\nConnect this phone over USB to a computer running " +
                "the rakulens host and select it there."
        }
    }

    private fun accessoryFrom(intent: Intent): UsbAccessory? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY, UsbAccessory::class.java)
        } else {
            @Suppress("DEPRECATION")
            intent.getParcelableExtra(UsbManager.EXTRA_ACCESSORY)
        }
}
