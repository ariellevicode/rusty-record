import java.util.Properties
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

android {
    compileSdk = 37
    namespace = "com.rustyrecord.app"
    defaultConfig {
        manifestPlaceholders["usesCleartextTraffic"] = "false"
        applicationId = "com.rustyrecord.app"
        minSdk = 24
        targetSdk = 37
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "1").toInt()
        versionName = tauriProperties.getProperty("tauri.android.versionName", "1.0")
    }
    buildTypes {
        getByName("debug") {
            manifestPlaceholders["usesCleartextTraffic"] = "true"
            isDebuggable = true
            isJniDebuggable = true
            isMinifyEnabled = false
            packaging {
                jniLibs.keepDebugSymbols.add("*/arm64-v8a/*.so")
                jniLibs.keepDebugSymbols.add("*/armeabi-v7a/*.so")
                jniLibs.keepDebugSymbols.add("*/x86/*.so")
                jniLibs.keepDebugSymbols.add("*/x86_64/*.so")
            }
        }
        getByName("release") {
            optimization {
               enable = true
            }
            proguardFiles(
                *fileTree(".") {
                  include("**/*.pro")
                  exclude("build/**")
                }.files.toTypedArray()
            )
        }
    }
    compileOptions {
        // NewPipe Extractor needs Java 17 APIs; desugaring backports them to old Androids.
        isCoreLibraryDesugaringEnabled = true
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    buildFeatures {
        buildConfig = true
    }
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.JVM_17
    }
}

rust {
    rootDirRel = "../../../"
}

dependencies {
    implementation("androidx.webkit:webkit:1.14.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.activity:activity-ktx:1.10.1")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.lifecycle:lifecycle-process:2.10.0")
    // Rusty Record: background playback (media session + notification).
    implementation("androidx.media:media:1.7.1")
    // Rusty Record: finds YouTube audio streams on Android (yt-dlp can't run here).
    implementation("com.github.TeamNewPipe:NewPipeExtractor:v0.27.1")
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    coreLibraryDesugaring("com.android.tools:desugar_jdk_libs_nio:2.1.5")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test.ext:junit:1.1.4")
    androidTestImplementation("androidx.test.espresso:espresso-core:3.5.0")
}

apply(from = file("tauri.build.gradle.kts"))

// The audio output library (oboe, used by rodio/cpal) is C++ and links against
// the NDK's shared C++ runtime, which Android doesn't ship. Package it with the
// Rust library so the app doesn't crash on start with "libc++_shared.so not found".
val cxxSharedDir = layout.buildDirectory.dir("cxx-shared/jniLibs")
val copyCxxShared by tasks.registering {
    val out = cxxSharedDir
    val rustLibs = file("src/main/jniLibs")
    outputs.dir(out)
    outputs.upToDateWhen { false }
    mustRunAfter(tasks.matching { it.name.startsWith("rustBuild") })
    doLast {
        val abis = mapOf(
            "arm64-v8a" to "aarch64-linux-android",
            "armeabi-v7a" to "arm-linux-androideabi",
            "x86" to "i686-linux-android",
            "x86_64" to "x86_64-linux-android",
        )
        // Tauri's CLI needs NDK_HOME to build, so it's always set here.
        val ndk = (System.getenv("NDK_HOME") ?: System.getenv("ANDROID_NDK_HOME"))?.let(::File)
            ?: throw GradleException("Set NDK_HOME to the Android NDK folder")
        val prebuilt = File(ndk, "toolchains/llvm/prebuilt").listFiles()?.firstOrNull()
            ?: throw GradleException("No NDK toolchain in $ndk")
        for ((abi, triple) in abis) {
            // Only for ABIs we actually built the Rust library for.
            if (!File(rustLibs, abi).isDirectory) continue
            val so = File(prebuilt, "sysroot/usr/lib/$triple/libc++_shared.so")
            if (so.isFile) so.copyTo(out.get().dir(abi).file("libc++_shared.so").asFile, overwrite = true)
        }
    }
}
// A plain folder: AGP 9 refuses a Provider here.
android.sourceSets.getByName("main").jniLibs.srcDir(cxxSharedDir.get().asFile)
tasks.matching { it.name.startsWith("merge") && it.name.endsWith("JniLibFolders") }.configureEach {
    dependsOn(copyCxxShared)
}
