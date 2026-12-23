plugins {
    id("net.neoforged.moddev") version "2.0.151"
}

version = property("mod_version") as String
group = property("maven_group") as String
val modId = property("mod_id") as String

base {
    archivesName.set(property("archives_base_name") as String)
}

repositories {
    mavenLocal()
    mavenCentral()
}

neoForge {
    version = property("neo_version") as String

    runs {
        register("client") {
            client()
        }
    }

    mods {
        register(modId) {
            sourceSet(sourceSets.main.get())
        }
    }
}

dependencies {
    // Publish WasmCore locally first via `./gradlew :java-lib:publishToMavenLocal`.
    val wasmcoreCoord = "dev.wasmcore:wasmcore:${property("wasmcore_version")}"
    implementation(wasmcoreCoord)
    jarJar(wasmcoreCoord)
}

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(21))
    }
}

tasks.processResources {
    val props = mapOf(
        "mod_id" to modId,
        "version" to project.version,
    )
    inputs.properties(props)
    filesMatching("META-INF/neoforge.mods.toml") {
        expand(props)
    }
}
