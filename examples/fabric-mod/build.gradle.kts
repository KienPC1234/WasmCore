plugins {
    id("net.fabricmc.fabric-loom-remap") version "1.20.2"
}

version = property("mod_version") as String
group = property("maven_group") as String

base {
    archivesName.set(property("archives_base_name") as String)
}

repositories {
    mavenLocal()
    mavenCentral()
}

dependencies {
    minecraft("com.mojang:minecraft:${property("minecraft_version")}")
    mappings("net.fabricmc:yarn:${property("yarn_mappings")}:v2")
    modImplementation("net.fabricmc:fabric-loader:${property("loader_version")}")
    modImplementation("net.fabricmc.fabric-api:fabric-api:${property("fabric_version")}")

    // WasmCore published locally via `./gradlew :java-lib:publishToMavenLocal`
    // and embedded via Fabric Jar-in-Jar (`include`).
    val wasmcoreCoord = "dev.wasmcore:wasmcore:${property("wasmcore_version")}"
    modImplementation(wasmcoreCoord)
    include(wasmcoreCoord)
}

java {
    toolchain {
        languageVersion.set(JavaLanguageVersion.of(21))
    }
}

tasks.processResources {
    val modVersion = project.version.toString()
    inputs.property("version", modVersion)
    filesMatching("fabric.mod.json") {
        expand("version" to modVersion)
    }
}
