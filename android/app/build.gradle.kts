// The Rust core must be built into src/main/jniLibs first, from the repository root:
//
//   cargo ndk -t arm64-v8a -P 28 -o android/app/src/main/jniLibs build -p rakulens-android --release
//
// (-P 28 = minSdk; the camera library libcamera2ndk only exists from API 24.)
//
// (inside `nix develop .#android`, which provides the SDK, NDK and cargo-ndk).
plugins {
    id("com.android.application")
}

android {
    namespace = "io.encryptedcicada.rakulens"
    compileSdk = 36

    defaultConfig {
        applicationId = "io.encryptedcicada.rakulens"
        minSdk = 28
        targetSdk = 36
        versionCode = 1
        versionName = "0.1.0"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
