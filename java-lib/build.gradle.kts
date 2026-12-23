import groovy.json.JsonSlurper
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.bundling.Jar
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.testing.logging.TestExceptionFormat
import org.gradle.language.jvm.tasks.ProcessResources
import org.tomlj.Toml
import java.util.jar.Manifest
import java.util.zip.ZipFile

buildscript {
    repositories {
        mavenCentral()
    }
    dependencies {
        // Real TOML parser used by verifyJar to validate META-INF/mods.toml and
        // META-INF/neoforge.mods.toml straight out of the packaged JAR.
        classpath("org.tomlj:tomlj:2.2.0")
    }
}

plugins {
    `java-library`
    `maven-publish`
}

java {
    toolchain {
        languageVersion = JavaLanguageVersion.of(21)
    }
    withSourcesJar()
    withJavadocJar()
}

tasks.named<Javadoc>("javadoc") {
    options.encoding = "UTF-8"
    (options as StandardJavadocDocletOptions).addStringOption("Xdoclint:none", "-quiet")
}

publishing {
    publications {
        register<MavenPublication>("mavenJava") {
            artifactId = "wasmcore"
            from(components["java"])
            pom {
                name.set("WasmCore")
                description.set("Shared WebAssembly (Wasmtime) runtime library mod for Minecraft.")
                licenses {
                    license {
                        name.set("MIT License")
                        url.set("https://opensource.org/licenses/MIT")
                    }
                }
            }
        }
    }
}

repositories {
    mavenCentral()
}

dependencies {
    // WasmCore is a pure library: the only dependencies are test-only JUnit 6 artifacts.
    testImplementation(platform("org.junit:junit-bom:6.1.3"))
    testImplementation("org.junit.jupiter:junit-jupiter")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

// ---------------------------------------------------------------------------
// Build configuration
// ---------------------------------------------------------------------------

val projectVersion: String = project.version.toString()

/**
 * CI packaging mode: skip the local `cargo build` of the native runtime and package
 * whatever pre-built libraries already exist under `src/main/resources/natives/`.
 * Enabled with `-PskipCargoBuild=true`. The example-wasm fixtures are still built
 * because the JUnit tests need them.
 */
val skipCargoBuild: Boolean = providers.gradleProperty("skipCargoBuild")
    .map { it.equals("true", ignoreCase = true) }
    .orElse(false)
    .get()

/** Stricter verification mode (`-PrequireAllNatives=true`): require all five platforms in the JAR. */
val requireAllNatives: Boolean = providers.gradleProperty("requireAllNatives")
    .map { it.equals("true", ignoreCase = true) }
    .orElse(false)
    .get()

/**
 * Local iteration speed-up: `-PfastNativeBuild=true` builds the `release-fast` Cargo
 * profile (no LTO, 16 codegen units) so changes to the runtime crate link in seconds
 * instead of minutes. The default dev mode still uses the real `release` profile, and
 * release/CI artifacts always come from `--release`.
 */
val fastNativeBuild: Boolean = providers.gradleProperty("fastNativeBuild")
    .map { it.equals("true", ignoreCase = true) }
    .orElse(false)
    .get()

/** The five native runtime targets shipped by the universal JAR: platform directory to library file name. */
val nativeTargets: List<Pair<String, String>> = listOf(
    "windows-x86_64" to "mc_wasm_runtime.dll",
    "linux-x86_64" to "libmc_wasm_runtime.so",
    "linux-aarch64" to "libmc_wasm_runtime.so",
    "macos-x86_64" to "libmc_wasm_runtime.dylib",
    "macos-aarch64" to "libmc_wasm_runtime.dylib",
)

// Host detection mirrors dev.wasmcore.internal.NativeLoader.normalizeOs / normalizeArch.
fun detectHostOs(): String {
    val os = System.getProperty("os.name", "").lowercase()
    return when {
        // "darwin" contains "win", so check macOS first.
        os.contains("mac") || os.contains("darwin") || os.contains("osx") -> "macos"
        os.contains("win") -> "windows"
        os.contains("linux") || os.contains("nux") -> "linux"
        else -> error("WasmCore: unsupported host operating system '${System.getProperty("os.name")}'")
    }
}

fun detectHostArch(): String {
    val arch = System.getProperty("os.arch", "").lowercase()
    return when (arch) {
        "amd64", "x86_64", "x64" -> "x86_64"
        "aarch64", "arm64" -> "aarch64"
        else -> error("WasmCore: unsupported host architecture '${System.getProperty("os.arch")}'")
    }
}

val hostPlatform = "${detectHostOs()}-${detectHostArch()}"
val hostNativeLibName: String = nativeTargets.firstOrNull { it.first == hostPlatform }?.second
    ?: error(
        "WasmCore: no native runtime target for host platform '$hostPlatform' " +
            "(supported: ${nativeTargets.joinToString { it.first }})"
    )

val rustRuntimeDir = rootProject.layout.projectDirectory.dir("rust-runtime")
val nativesResourcesDir = layout.projectDirectory.dir("src/main/resources/natives")
val exampleWasmDir = rootProject.layout.projectDirectory.dir("example-wasm")
val exampleWasiDir = rootProject.layout.projectDirectory.dir("example-wasi")
val wasmcoreGuestDir = rootProject.layout.projectDirectory.dir("wasmcore-guest")

// ---------------------------------------------------------------------------
// Native runtime: local dev mode (default) builds cargo and copies the host library
// ---------------------------------------------------------------------------

if (!skipCargoBuild) {
    val nativeProfile = if (fastNativeBuild) "release-fast" else "release"
    val cargoArgs = if (fastNativeBuild) {
        listOf("cargo", "build", "--profile", "release-fast")
    } else {
        listOf("cargo", "build", "--release")
    }
    val cargoReleaseBinary = rustRuntimeDir.file("target/$nativeProfile/$hostNativeLibName")

    val cargoBuildNative = tasks.register<Exec>("cargoBuildNative") {
        group = "build"
        description = "Compiles the WasmCore Rust runtime for $hostPlatform with `cargo build --profile $nativeProfile`."
        workingDir(rustRuntimeDir.asFile)
        commandLine(cargoArgs)
        inputs.files(rustRuntimeDir.file("Cargo.toml"), rustRuntimeDir.file("Cargo.lock"))
        inputs.dir(rustRuntimeDir.dir("src"))
        inputs.property("nativeProfile", nativeProfile)
        outputs.file(cargoReleaseBinary)
    }

    val copyNativeLibrary = tasks.register<Copy>("copyNativeLibrary") {
        group = "build"
        description = "Copies the compiled native runtime into java-lib/src/main/resources/natives/$hostPlatform/."
        dependsOn(cargoBuildNative)
        from(cargoReleaseBinary)
        into(nativesResourcesDir.dir(hostPlatform))
    }

    // Ensure every consumer (jar, classes, tests) sees the freshly built native runtime.
    tasks.named<ProcessResources>("processResources") {
        dependsOn(copyNativeLibrary)
    }
    tasks.named<Test>("test") {
        dependsOn(copyNativeLibrary)
    }
}

// With -PskipCargoBuild=true no cargo task is registered at all; processResources simply
// packages whatever files already exist under src/main/resources/natives/ (the CI
// packaging job downloads the five pre-built artifacts there first).

// ---------------------------------------------------------------------------
// Resources: expand ${version} in all loader metadata files
// ---------------------------------------------------------------------------

tasks.named<ProcessResources>("processResources") {
    val tokens = mapOf("version" to projectVersion)
    inputs.properties(tokens)
    filteringCharset = "UTF-8"
    filesMatching(listOf("fabric.mod.json", "META-INF/neoforge.mods.toml", "META-INF/mods.toml")) {
        expand(tokens)
    }
}

// ---------------------------------------------------------------------------
// Universal JAR: one artifact for Fabric, Quilt, NeoForge and Forge
// ---------------------------------------------------------------------------

val jarTask = tasks.named<Jar>("jar") {
    archiveBaseName.set("wasmcore")
    // Reproducible archive: stable entry order and fixed timestamps, so identical sources
    // produce a byte-identical JAR.
    isPreserveFileTimestamps = false
    isReproducibleFileOrder = true
    manifest {
        attributes(
            // Clean JPMS module resolution on Forge/NeoForge.
            "Automatic-Module-Name" to "dev.wasmcore",
            "Implementation-Title" to "WasmCore",
            "Implementation-Version" to projectVersion,
            // Tells FML that this JAR is a regular mod (loaded via lowcodefml).
            "FMLModType" to "MOD",
        )
    }
}

// ---------------------------------------------------------------------------
// example-wasm -> fixtures for the integration tests (always built, even in CI
// packaging mode, because the JUnit tests execute the real wasm binaries)
// ---------------------------------------------------------------------------

val exampleWasmV1 = exampleWasmDir.file("target/wasm32-unknown-unknown/release/wasmcore_example.wasm")
val exampleWasmV2 = exampleWasmDir.file("target-v2/wasm32-unknown-unknown/release/wasmcore_example.wasm")
val exampleWasi = exampleWasiDir.file("target/wasm32-wasip1/release/wasmcore-example-wasi.wasm")

val buildExampleWasm = tasks.register<Exec>("buildExampleWasm") {
    group = "verification"
    description = "Builds example-wasm (default v1 variant) for wasm32-unknown-unknown."
    workingDir(exampleWasmDir.asFile)
    commandLine("cargo", "build", "--release", "--target", "wasm32-unknown-unknown")
    inputs.files(exampleWasmDir.file("Cargo.toml"), exampleWasmDir.file("Cargo.lock"))
    inputs.dir(exampleWasmDir.dir("src"))
    inputs.files(wasmcoreGuestDir.file("Cargo.toml"))
    inputs.dir(wasmcoreGuestDir.dir("src"))
    outputs.file(exampleWasmV1)
}

val buildExampleWasmV2 = tasks.register<Exec>("buildExampleWasmV2") {
    group = "verification"
    description = "Builds example-wasm (v2 variant) for wasm32-unknown-unknown into example-wasm/target-v2/."
    workingDir(exampleWasmDir.asFile)
    commandLine(
        "cargo", "build", "--release", "--target", "wasm32-unknown-unknown",
        "--features", "v2", "--target-dir", "target-v2",
    )
    inputs.files(exampleWasmDir.file("Cargo.toml"), exampleWasmDir.file("Cargo.lock"))
    inputs.dir(exampleWasmDir.dir("src"))
    inputs.files(wasmcoreGuestDir.file("Cargo.toml"))
    inputs.dir(wasmcoreGuestDir.dir("src"))
    outputs.file(exampleWasmV2)
}

val buildExampleWasi = tasks.register<Exec>("buildExampleWasi") {
    group = "verification"
    description = "Builds example-wasi for wasm32-wasip1."
    workingDir(exampleWasiDir.asFile)
    commandLine("cargo", "build", "--release", "--target", "wasm32-wasip1")
    inputs.file(exampleWasiDir.file("Cargo.toml"))
    inputs.dir(exampleWasiDir.dir("src"))
    outputs.file(exampleWasi)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

tasks.named<Test>("test") {
    useJUnitPlatform()

    dependsOn(buildExampleWasm, buildExampleWasmV2, buildExampleWasi)

    systemProperty("wasmcore.test.wasm.v1", exampleWasmV1.asFile.absolutePath)
    systemProperty("wasmcore.test.wasm.v2", exampleWasmV2.asFile.absolutePath)
    systemProperty("wasmcore.test.wasi", exampleWasi.asFile.absolutePath)

    // Re-run tests whenever the fixture binaries change.
    inputs.files(exampleWasmV1, exampleWasmV2, exampleWasi)
        .withPropertyName("exampleWasmBinaries")
        .withPathSensitivity(PathSensitivity.NONE)

    testLogging {
        events("passed", "skipped", "failed")
        exceptionFormat = TestExceptionFormat.FULL
        showStandardStreams = false
    }
}

// ---------------------------------------------------------------------------
// verifyJar: inspect the packaged JAR (wired into `check`, so `./gradlew build` runs it)
// ---------------------------------------------------------------------------

val verifyJar = tasks.register("verifyJar") {
    group = "verification"
    description = "Inspects the built JAR: loader metadata (version-expanded, valid), manifest entries and native layout."
    dependsOn(jarTask)

    val jarFile = jarTask.flatMap { it.archiveFile }
    val expectedVersion = projectVersion
    val allNativeEntries = nativeTargets.map { (platform, lib) -> "natives/$platform/$lib" }
    val requireEveryNative = requireAllNatives
    val hostPlatformName = hostPlatform

    doLast {
        val file = jarFile.get().asFile
        check(file.isFile) { "JAR not found: $file" }

        ZipFile(file).use { zip ->
            val fileEntries = zip.entries().asSequence()
                .filter { !it.isDirectory }
                .map { it.name }
                .toSet()

            fun bytes(entry: String): ByteArray {
                val zipEntry = zip.getEntry(entry) ?: throw IllegalStateException("Missing JAR entry: $entry")
                return zip.getInputStream(zipEntry).use { it.readBytes() }
            }

            fun text(entry: String): String = bytes(entry).toString(Charsets.UTF_8)

            // Square PNG icon referenced by the loader metadata (Fabric/Quilt "icon",
            // Forge/NeoForge "logoFile"): verify the PNG signature and IHDR dimensions.
            fun verifyIcon(entry: String) {
                check(entry in fileEntries) { "Missing icon in JAR: $entry" }
                val data = bytes(entry)
                val signature = byteArrayOf(0x89.toByte(), 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A)
                check(data.size >= 24 && signature.indices.all { data[it] == signature[it] }) {
                    "$entry is not a valid PNG file"
                }
                fun intAt(offset: Int): Int =
                    ((data[offset].toInt() and 0xFF) shl 24) or
                        ((data[offset + 1].toInt() and 0xFF) shl 16) or
                        ((data[offset + 2].toInt() and 0xFF) shl 8) or
                        (data[offset + 3].toInt() and 0xFF)
                val width = intAt(16)
                val height = intAt(20)
                check(width > 0 && width == height) {
                    "$entry must be a square PNG, got ${width}x${height}"
                }
            }

            // ---- 1. Multi-loader metadata: present, version-expanded, parseable ----
            val fabricText = text("fabric.mod.json")
            val neoforgeText = text("META-INF/neoforge.mods.toml")
            val forgeText = text("META-INF/mods.toml")

            for ((name, content) in mapOf(
                "fabric.mod.json" to fabricText,
                "META-INF/neoforge.mods.toml" to neoforgeText,
                "META-INF/mods.toml" to forgeText,
            )) {
                check(!content.contains("\${version}")) { "$name still contains an unexpanded \${version} placeholder" }
                check(content.contains(expectedVersion)) { "$name does not contain the resolved version '$expectedVersion'" }
            }

            // fabric.mod.json must be valid JSON with the expected loader fields.
            @Suppress("UNCHECKED_CAST")
            val fabric = JsonSlurper().parseText(fabricText) as Map<String, Any?>
            check(fabric["schemaVersion"] == 1) { "fabric.mod.json: schemaVersion must be 1, was '${fabric["schemaVersion"]}'" }
            check(fabric["id"] == "wasmcore") { "fabric.mod.json: id must be 'wasmcore', was '${fabric["id"]}'" }
            check(fabric["version"] == expectedVersion) { "fabric.mod.json: version must be '$expectedVersion', was '${fabric["version"]}'" }
            check(fabric["name"] == "WasmCore") { "fabric.mod.json: name must be 'WasmCore', was '${fabric["name"]}'" }
            check(fabric["license"] == "MIT") { "fabric.mod.json: license must be 'MIT', was '${fabric["license"]}'" }
            check(fabric["environment"] == "*") { "fabric.mod.json: environment must be '*', was '${fabric["environment"]}'" }
            check((fabric["description"] as? String)?.isNotBlank() == true) { "fabric.mod.json: description must not be empty" }
            check(fabric["icon"] == "assets/wasmcore/icon.png") {
                "fabric.mod.json: icon must be 'assets/wasmcore/icon.png', was '${fabric["icon"]}'"
            }
            check(fabric["entrypoints"] == null) { "fabric.mod.json: a pure library mod must not declare entrypoints" }
            @Suppress("UNCHECKED_CAST")
            val custom = fabric["custom"] as? Map<String, Any?>
            @Suppress("UNCHECKED_CAST")
            val modmenu = custom?.get("modmenu") as? Map<String, Any?>
            val badges = modmenu?.get("badges") as? List<*>
            check(badges?.contains("library") == true) { "fabric.mod.json: custom.modmenu.badges must contain 'library'" }

            // mods.toml / neoforge.mods.toml: parse with a real TOML parser (tomlj) and
            // assert the lowcodefml library-mod setup.
            fun verifyLoaderToml(name: String, content: String) {
                val parsed = Toml.parse(content)
                check(!parsed.hasErrors()) {
                    "$name: invalid TOML: " + parsed.errors().joinToString("; ") { it.toString() }
                }
                check(parsed.getString("modLoader") == "lowcodefml") {
                    "$name: modLoader must be 'lowcodefml', was '${parsed.getString("modLoader")}'"
                }
                check(parsed.getString("loaderVersion") == "[1,)") {
                    "$name: loaderVersion must be '[1,)', was '${parsed.getString("loaderVersion")}'"
                }
                check(parsed.getString("license") == "MIT") {
                    "$name: license must be 'MIT', was '${parsed.getString("license")}'"
                }
                val mods = parsed.getArray("mods")
                check(mods != null && mods.size() == 1) {
                    "$name: expected exactly one [[mods]] entry, found ${mods?.size() ?: 0}"
                }
                val mod = mods.getTable(0) ?: throw IllegalStateException("$name: [[mods]] entry is not a table")
                check(mod.getString("modId") == "wasmcore") {
                    "$name: modId must be 'wasmcore', was '${mod.getString("modId")}'"
                }
                check(mod.getString("version") == expectedVersion) {
                    "$name: version must be '$expectedVersion', was '${mod.getString("version")}'"
                }
                check(mod.getString("displayName") == "WasmCore") {
                    "$name: displayName must be 'WasmCore', was '${mod.getString("displayName")}'"
                }
                check(mod.getString("logoFile") == "wasmcore.png") {
                    "$name: logoFile must be 'wasmcore.png', was '${mod.getString("logoFile")}'"
                }
                check(!mod.getString("description").isNullOrBlank()) {
                    "$name: description must be a non-empty string"
                }
            }
            verifyLoaderToml("META-INF/neoforge.mods.toml", neoforgeText)
            verifyLoaderToml("META-INF/mods.toml", forgeText)

            // ---- Icons referenced by the metadata: Fabric/Quilt icon + Forge/NeoForge logo ----
            verifyIcon("assets/wasmcore/icon.png")
            verifyIcon("wasmcore.png")

            // ---- 2. Manifest attributes ----
            val manifestEntry = zip.getEntry("META-INF/MANIFEST.MF")
                ?: throw IllegalStateException("Missing JAR entry: META-INF/MANIFEST.MF")
            val attributes = Manifest(zip.getInputStream(manifestEntry)).mainAttributes
            fun manifestAttr(name: String): String? = attributes.getValue(name)
            check(manifestAttr("Automatic-Module-Name") == "dev.wasmcore") {
                "MANIFEST.MF: Automatic-Module-Name must be 'dev.wasmcore', was '${manifestAttr("Automatic-Module-Name")}'"
            }
            check(manifestAttr("Implementation-Title") == "WasmCore") {
                "MANIFEST.MF: Implementation-Title must be 'WasmCore', was '${manifestAttr("Implementation-Title")}'"
            }
            check(manifestAttr("Implementation-Version") == expectedVersion) {
                "MANIFEST.MF: Implementation-Version must be '$expectedVersion', was '${manifestAttr("Implementation-Version")}'"
            }
            check(manifestAttr("FMLModType") == "MOD") {
                "MANIFEST.MF: FMLModType must be 'MOD', was '${manifestAttr("FMLModType")}'"
            }

            // ---- 3. Native runtime layout ----
            if (requireEveryNative) {
                val missingNatives = allNativeEntries.filter { it !in fileEntries }
                check(missingNatives.isEmpty()) { "Universal JAR is missing native libraries: $missingNatives" }
            } else {
                val hostEntry = allNativeEntries.firstOrNull { it.startsWith("natives/$hostPlatformName/") }
                check(hostEntry != null && hostEntry in fileEntries) {
                    "JAR has no native runtime for the build host ($hostPlatformName); expected $hostEntry. " +
                        "Run the default (dev) build, or use -PrequireAllNatives=true for a universal JAR."
                }
            }

            val packagedNatives = fileEntries.filter { it.startsWith("natives/") }.sorted()
            logger.lifecycle("verifyJar: ${file.name} OK")
            logger.lifecycle("  metadata : fabric.mod.json, META-INF/neoforge.mods.toml, META-INF/mods.toml (version=$expectedVersion, modId=wasmcore)")
            logger.lifecycle("  manifest : Automatic-Module-Name=dev.wasmcore, Implementation-Title=WasmCore, FMLModType=MOD")
            logger.lifecycle("  icons    : assets/wasmcore/icon.png (Fabric/Quilt), wasmcore.png (Forge/NeoForge)")
            logger.lifecycle("  natives  : ${packagedNatives.joinToString(", ")}")
            if (!requireEveryNative) {
                val notPackaged = allNativeEntries.filter { it !in fileEntries }
                if (notPackaged.isNotEmpty()) {
                    logger.lifecycle("  note     : non-host native libraries not in this JAR (expected outside CI packaging mode): ${notPackaged.joinToString(", ")}")
                }
            }
        }
    }
}

tasks.named("check") {
    dependsOn(verifyJar)
}
