plugins {
    id("com.android.application")
}

android {
    namespace = "com.junkyard.studio.companion"
    compileSdk = 36

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    defaultConfig {
        applicationId = "com.junkyard.studio.companion"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
    }

    signingConfigs {
        val releaseStoreFile = providers.environmentVariable("ANDROID_KEYSTORE_FILE").orNull
        val releaseStorePassword = providers.environmentVariable("ANDROID_KEYSTORE_PASSWORD").orNull
        val releaseKeyAlias = providers.environmentVariable("ANDROID_KEY_ALIAS").orNull
        val releaseKeyPassword = providers.environmentVariable("ANDROID_KEY_PASSWORD").orNull
        if (listOf(releaseStoreFile, releaseStorePassword, releaseKeyAlias, releaseKeyPassword)
                .all { !it.isNullOrBlank() }) {
            create("release") {
                storeFile = file(releaseStoreFile!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.findByName("release")
        }
    }
}
