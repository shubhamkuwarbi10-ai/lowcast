import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// Release signing: point LOWCAST_KEYSTORE_PROPERTIES (environment variable) at a properties
// file with storeFile, storePassword, keyAlias and keyPassword. The key never lives in this
// repository. Without it, release builds are debug-signed, which is fine for building it
// yourself but cannot update an app installed from the official release.
val releaseKeys: Properties? = System.getenv("LOWCAST_KEYSTORE_PROPERTIES")
    ?.let { file(it) }
    ?.takeIf { it.isFile }
    ?.let { f -> Properties().apply { f.inputStream().use { load(it) } } }

android {
    namespace = "dev.lowcast.receiver"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.lowcast.receiver"
        minSdk = 23 // Android 6.0: covers practically every Android TV in use
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
    }

    signingConfigs {
        if (releaseKeys != null) {
            create("release") {
                storeFile = file(releaseKeys.getProperty("storeFile"))
                storePassword = releaseKeys.getProperty("storePassword")
                keyAlias = releaseKeys.getProperty("keyAlias")
                keyPassword = releaseKeys.getProperty("keyPassword")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = if (releaseKeys != null) signingConfigs.getByName("release") else signingConfigs.getByName("debug")
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
}

// No dependencies on purpose: only the platform's MediaCodec, NsdManager and sockets.
