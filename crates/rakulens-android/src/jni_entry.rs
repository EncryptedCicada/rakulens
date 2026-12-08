//! JNI entry points called by `io.encryptedcicada.rakulens.Native` (Kotlin).
//!
//! \[**NOTE**\]: Function names are dictated by JNI: `Java_<package with _>_<class>_<method>`.
//! Renaming the Kotlin package, class or methods requires renaming these too.

use std::fs::File;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use jni::JNIEnv;
use jni::objects::{JClass, JString};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint};
use log::{LevelFilter, error, info, warn};

use crate::camera;
use crate::capabilities::PhoneCapabilities;
use crate::media::{MediaBackend, NoMedia};
use crate::stream::CameraBackend;
use crate::session::AccessorySession;
use crate::transport;

/// The one running accessory session (the phone can only be one accessory at a time).
struct Running {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

fn init_logging() {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(LevelFilter::Debug)
            .with_tag("rakulens"),
    );

    // NOTE: On Android a panic message goes to stderr, which is discarded: a panicking
    // session thread would just vanish. Route panics to logcat instead.
    static PANIC_HOOK: std::sync::Once = std::sync::Once::new();
    PANIC_HOOK.call_once(|| {
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            let thread = std::thread::current();
            error!(
                "PANIC in thread '{}': {panic}\n{}",
                thread.name().unwrap_or("unnamed"),
                std::backtrace::Backtrace::force_capture()
            );
            default_hook(panic);
        }));
    });
}

/// `Native.nativeStart(fd: Int, deviceName: String): Boolean`
///
/// Takes ownership of `fd` (Kotlin must have called `ParcelFileDescriptor.detachFd()`), and
/// serves the protocol on a background thread. Returns `false` if a session is already
/// running, in which case `fd` is closed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_encryptedcicada_rakulens_Native_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    fd: jint,
    device_name: JString,
) -> jboolean {
    init_logging();

    // SAFETY: Kotlin detached this fd from its ParcelFileDescriptor, so we are its sole owner.
    let file = unsafe { File::from_raw_fd(fd) };

    let device_name: String = env
        .get_string(&device_name)
        .map(Into::into)
        .unwrap_or_else(|_| "Android device".to_string());

    let mut running = RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if running.as_ref().is_some_and(|r| !r.thread.is_finished()) {
        warn!("nativeStart called while a session is running; closing the new fd.");
        return JNI_FALSE;
    }

    let writer = match file.try_clone() {
        Ok(writer) => writer,
        Err(e) => {
            error!("Could not duplicate accessory fd: {e}");
            return JNI_FALSE;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let spawned = std::thread::Builder::new()
        .name("rakulens-accessory".into())
        .spawn(move || {
            // Enumerate on the session thread: the camera service can take a moment.
            let capabilities = camera::enumerate().unwrap_or_else(|e| {
                warn!("Camera enumeration failed, offering no cameras: {e}");
                PhoneCapabilities::default()
            });
            let backend: Box<dyn MediaBackend> = match CameraBackend::new() {
                Ok(backend) => Box::new(backend),
                Err(e) => {
                    warn!("Couldn't start the stream thread, streaming disabled: {e}");
                    Box::new(NoMedia)
                }
            };
            let session = AccessorySession::new(
                device_name,
                env!("CARGO_PKG_VERSION"),
                capabilities,
                backend,
            );
            match transport::serve(file, writer, session, &thread_stop) {
                Ok(()) => info!("Accessory session ended."),
                Err(e) => warn!("Accessory session failed: {e}"),
            }
        });

    match spawned {
        Ok(thread) => {
            *running = Some(Running { stop, thread });
            JNI_TRUE
        }
        Err(e) => {
            error!("Could not spawn accessory thread: {e}");
            JNI_FALSE
        }
    }
}

/// `Native.nativeStop()`
///
/// Asks the session to stop. Doesn't wait: the thread notices on its next read, or exits
/// on its own when the accessory detaches (reads fail).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_encryptedcicada_rakulens_Native_nativeStop(
    _env: JNIEnv,
    _class: JClass,
) {
    let mut running = RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(running) = running.take() {
        running.stop.store(true, Ordering::Relaxed);
        info!("Stop requested by app.");
    }
}

/// `Native.nativeIsRunning(): Boolean`. Lets the service notice the session ended.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_encryptedcicada_rakulens_Native_nativeIsRunning(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    let running = RUNNING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if running.as_ref().is_some_and(|r| !r.thread.is_finished()) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}
