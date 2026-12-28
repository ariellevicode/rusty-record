plugins {
    `kotlin-dsl`
}

gradlePlugin {
    plugins {
        create("pluginsForCoolKids") {
            id = "rust"
            implementationClass = "RustPlugin"
        }
    }
}

repositories {
    google()
    mavenCentral()
}

dependencies {
    compileOnly(gradleApi())
    implementation("com.android.tools.build:gradle:9.5.3")
    // The Android plugin brings an older Kotlin along, and what is loaded here
    // wins over ../build.gradle.kts. Keep both on the same version.
    runtimeOnly("org.jetbrains.kotlin:kotlin-gradle-plugin:2.5.0")
}

