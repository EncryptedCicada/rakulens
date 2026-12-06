package io.encryptedcicada.rakulens

/**
 * Bridge to the Rust core (`crates/rakulens-android`, loaded as `librakulens_android.so`).
 *
 * NOTE: The JNI symbol names in `jni_entry.rs` are derived from this package, class and the
 * method names. Rename both sides together.
 */
object Native {
    init {
        System.loadLibrary("rakulens_android")
    }

    /**
     * Starts serving the Rakulens protocol on the accessory [fd] on a background thread.
     * Takes ownership of [fd] (it must come from `ParcelFileDescriptor.detachFd()`).
     * Returns false if a session is already running.
     */
    @JvmStatic
    external fun nativeStart(fd: Int, deviceName: String): Boolean

    /** Asks the running session to stop. Returns immediately. */
    @JvmStatic
    external fun nativeStop()

    /** Whether the session thread is still alive. */
    @JvmStatic
    external fun nativeIsRunning(): Boolean
}
