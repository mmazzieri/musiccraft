import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

// The library the app shares with the desktop, built by cargo-ndk from crates/ffi.
val rustLibs = layout.buildDirectory.dir("rust/jniLibs")
val repository = rootDir.resolve("../..")

val buildRust by tasks.registering(Exec::class) {
    description = "Builds musiccraft-ffi for the phone's processors."
    workingDir = repository
    val out = rustLibs.get().asFile.absolutePath
    commandLine(
        "cargo", "ndk", "--platform", "26", "-t", "arm64-v8a", "-t", "x86_64", "-o", out,
        "build", "--release", "-p", "musiccraft-ffi",
    )
    inputs.dir(repository.resolve("crates/ffi"))
    inputs.dir(repository.resolve("crates/library"))
    inputs.file(repository.resolve("Cargo.lock"))
    outputs.dir(out)
}

// The version people see is the workspace's; the number Play needs grows with every build the
// Play workflow makes (MUSICCRAFT_VERSION_CODE), and is 1 for a build on a computer.
val workspaceVersion = Regex("""(?m)^version\s*=\s*"([^"]+)"""")
    .find(repository.resolve("Cargo.toml").readText())?.groupValues?.get(1) ?: "0.0.0"

// A build for Play is signed with the upload key, which the Play workflow writes from the
// repository's secrets; without it the release build is left unsigned.
val uploadKeystore = System.getenv("PLAY_UPLOAD_KEYSTORE_FILE")?.let(::file)?.takeIf { it.isFile }

android {
    namespace = "it.mauromazzieri.musiccraft"
    compileSdk = 36

    defaultConfig {
        applicationId = "it.mauromazzieri.musiccraft"
        minSdk = 26
        targetSdk = 36
        versionCode = System.getenv("MUSICCRAFT_VERSION_CODE")?.toIntOrNull() ?: 1
        versionName = workspaceVersion
        ndk { abiFilters += listOf("arm64-v8a", "x86_64") }
    }

    signingConfigs {
        if (uploadKeystore != null) {
            create("upload") {
                storeFile = uploadKeystore
                storePassword = System.getenv("PLAY_UPLOAD_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("PLAY_UPLOAD_KEY_ALIAS")
                keyPassword = System.getenv("PLAY_UPLOAD_KEY_PASSWORD")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            if (uploadKeystore != null) signingConfig = signingConfigs.getByName("upload")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures { compose = true }

    sourceSets {
        getByName("main") { jniLibs.srcDir(rustLibs) }
    }
}

kotlin {
    compilerOptions { jvmTarget.set(JvmTarget.JVM_17) }
}

tasks.named("preBuild") { dependsOn(buildRust) }

dependencies {
    val compose = platform("androidx.compose:compose-bom:2025.05.01")
    implementation(compose)
    implementation("androidx.core:core-ktx:1.16.0")
    implementation("androidx.activity:activity-compose:1.10.1")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.9.0")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-core")
    implementation("androidx.media3:media3-exoplayer:1.6.1")
    implementation("androidx.media3:media3-session:1.6.1")
}
