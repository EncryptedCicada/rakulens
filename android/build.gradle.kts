// Thin Kotlin shell around the Rust core (crates/rakulens-android). See app/build.gradle.kts.
plugins {
    // AGP 9 compiles Kotlin itself; no separate Kotlin plugin needed.
    id("com.android.application") version "9.3.2" apply false
}
