import groovy.json.JsonSlurper
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.testing.Test

plugins {
    `java-library`
}

java {
    toolchain {
        languageVersion = JavaLanguageVersion.of(21)
    }
}

repositories {
    mavenCentral()
}

val jmhVersion = "1.37"

dependencies {
    implementation(project(":java-lib"))
    implementation("org.openjdk.jmh:jmh-core:$jmhVersion")
    annotationProcessor("org.openjdk.jmh:jmh-generator-annprocess:$jmhVersion")

    testImplementation(platform("org.junit:junit-bom:6.1.3"))
    testImplementation("org.junit.jupiter:junit-jupiter")
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

val terrainWasmDir = layout.projectDirectory.dir("terrain-wasm")
val pathfindWasmDir = layout.projectDirectory.dir("pathfind-wasm")
val wasmcoreGuestDir = rootProject.layout.projectDirectory.dir("wasmcore-guest")
val terrainWasmBinary = terrainWasmDir.file("target/wasm32-unknown-unknown/release/terrain_wasm.wasm")
val pathfindWasmBinary = pathfindWasmDir.file("target/wasm32-unknown-unknown/release/pathfind_wasm.wasm")
val resultsDir = layout.projectDirectory.dir("results")

val existingRustFlags = System.getenv("RUSTFLAGS")?.trim().orEmpty()
val terrainRustFlags = listOf(existingRustFlags, "-C target-feature=+simd128")
    .filter { it.isNotEmpty() }
    .joinToString(" ")

val buildTerrainWasm = tasks.register<Exec>("buildTerrainWasm") {
    group = "benchmark"
    description = "Builds benchmarks/terrain-wasm for wasm32-unknown-unknown (--release, +simd128)."
    workingDir(terrainWasmDir.asFile)
    environment("RUSTFLAGS", terrainRustFlags)
    commandLine("cargo", "build", "--release", "--target", "wasm32-unknown-unknown")
    inputs.files(terrainWasmDir.file("Cargo.toml"))
    inputs.dir(terrainWasmDir.dir("src"))
    inputs.files(wasmcoreGuestDir.file("Cargo.toml"))
    inputs.dir(wasmcoreGuestDir.dir("src"))
    inputs.property("rustFlags", terrainRustFlags)
    outputs.file(terrainWasmBinary)
}

val buildPathfindWasm = tasks.register<Exec>("buildPathfindWasm") {
    group = "benchmark"
    description = "Builds benchmarks/pathfind-wasm for wasm32-unknown-unknown (--release)."
    workingDir(pathfindWasmDir.asFile)
    commandLine("cargo", "build", "--release", "--target", "wasm32-unknown-unknown")
    inputs.files(pathfindWasmDir.file("Cargo.toml"))
    inputs.dir(pathfindWasmDir.dir("src"))
    inputs.files(wasmcoreGuestDir.file("Cargo.toml"))
    inputs.dir(wasmcoreGuestDir.dir("src"))
    outputs.file(pathfindWasmBinary)
}

tasks.named<Test>("test") {
    useJUnitPlatform()
    dependsOn(buildTerrainWasm, buildPathfindWasm)
    systemProperty("wasmcore.bench.terrain.wasm", terrainWasmBinary.asFile.absolutePath)
    systemProperty("wasmcore.bench.pathfind.wasm", pathfindWasmBinary.asFile.absolutePath)
    inputs.files(terrainWasmBinary, pathfindWasmBinary)
        .withPropertyName("benchWasmBinaries")
        .withPathSensitivity(PathSensitivity.NONE)
    testLogging {
        events("passed", "skipped", "failed")
    }
}

fun configureJmhTask(
    task: JavaExec,
    forks: Int,
    warmupIterations: Int,
    warmupTime: String?,
    measurementIterations: Int,
    measurementTime: String?,
    jsonOutputFile: File,
    printMarkdownTable: Boolean,
) {
    task.group = "benchmark"
    task.dependsOn(tasks.named("classes"), buildTerrainWasm)
    task.classpath = sourceSets.main.get().runtimeClasspath
    task.mainClass.set("org.openjdk.jmh.Main")
    task.jvmArgs("-Dwasmcore.bench.terrain.wasm=${terrainWasmBinary.asFile.absolutePath}")
    val jmhArgs = mutableListOf(
        "dev.wasmcore.bench.TerrainBenchmark",
        "-f", forks.toString(),
        "-wi", warmupIterations.toString(),
    )
    if (warmupTime != null) {
        jmhArgs.addAll(listOf("-w", warmupTime))
    }
    jmhArgs.addAll(listOf("-i", measurementIterations.toString()))
    if (measurementTime != null) {
        jmhArgs.addAll(listOf("-r", measurementTime))
    }
    jmhArgs.addAll(
        listOf(
            "-bm", "avgt",
            "-tu", "ms",
            "-prof", "gc",
            "-rf", "json",
            "-rff", jsonOutputFile.absolutePath,
        )
    )
    task.args = jmhArgs
    task.doFirst {
        resultsDir.asFile.mkdirs()
    }
    if (printMarkdownTable) {
        task.doLast {
            if (!jsonOutputFile.isFile) {
                return@doLast
            }
            @Suppress("UNCHECKED_CAST")
            val entries = JsonSlurper().parse(jsonOutputFile) as List<Map<String, Any?>>
            println()
            println("| Benchmark | Mode | Score (ms/op) | Error | gc.alloc.rate.norm (B/op) |")
            println("| :--- | :--- | ---: | ---: | ---: |")
            for (entry in entries) {
                val bench = (entry["benchmark"] as String).substringAfterLast('.')
                val mode = entry["mode"] as String
                @Suppress("UNCHECKED_CAST")
                val primary = entry["primaryMetric"] as Map<String, Any?>
                val score = (primary["score"] as Number).toDouble()
                val err = (primary["scoreError"] as? Number)?.toDouble() ?: Double.NaN
                val errStr = if (err.isNaN()) "N/A" else String.format("%.4f", err)
                @Suppress("UNCHECKED_CAST")
                val secondary = entry["secondaryMetrics"] as? Map<String, Map<String, Any?>>
                val allocNorm = (secondary?.get("·gc.alloc.rate.norm")?.get("score")
                    ?: secondary?.get("gc.alloc.rate.norm")?.get("score")) as? Number
                val allocStr = if (allocNorm == null) "N/A" else String.format("%.1f", allocNorm.toDouble())
                println("| `$bench` | `$mode` | ${String.format("%.4f", score)} | ±$errStr | $allocStr |")
            }
            println()
        }
    }
}

tasks.register<JavaExec>("jmhQuick") {
    description = "Stabilized quick JMH run (1 fork, 4 warmup x 1s, 5 measurement x 1s) with GC profiler."
    configureJmhTask(
        task = this,
        forks = 1,
        warmupIterations = 4,
        warmupTime = "1s",
        measurementIterations = 5,
        measurementTime = "1s",
        jsonOutputFile = resultsDir.file("jmh-quick-result.json").asFile,
        printMarkdownTable = true,
    )
}

tasks.register<JavaExec>("jmh") {
    description = "Full JMH run (2 forks, 5 warmup, 5 measurement iterations) saving benchmarks/results/jmh-result.json."
    configureJmhTask(
        task = this,
        forks = 2,
        warmupIterations = 5,
        warmupTime = null,
        measurementIterations = 5,
        measurementTime = null,
        jsonOutputFile = resultsDir.file("jmh-result.json").asFile,
        printMarkdownTable = true,
    )
}

tasks.register<JavaExec>("jmhPathfindQuick") {
    group = "benchmark"
    description = "Quick JMH run for 3D voxel A* pathfinding (1 fork, 3 warmup x 1s, 5 measurement x 1s) with GC profiler."
    dependsOn(tasks.named("classes"), buildPathfindWasm)
    classpath = sourceSets.main.get().runtimeClasspath
    mainClass.set("org.openjdk.jmh.Main")
    jvmArgs("-Dwasmcore.bench.pathfind.wasm=${pathfindWasmBinary.asFile.absolutePath}")
    val jsonOutputFile = resultsDir.file("jmh-pathfind-quick.json").asFile
    args = listOf(
        "dev.wasmcore.bench.PathfindingBenchmark",
        "-f", "1",
        "-wi", "3", "-w", "1s",
        "-i", "5", "-r", "1s",
        "-bm", "avgt",
        "-tu", "ms",
        "-prof", "gc",
        "-rf", "json",
        "-rff", jsonOutputFile.absolutePath,
    )
    doFirst {
        resultsDir.asFile.mkdirs()
    }
    doLast {
        if (!jsonOutputFile.isFile) {
            return@doLast
        }
        @Suppress("UNCHECKED_CAST")
        val entries = JsonSlurper().parse(jsonOutputFile) as List<Map<String, Any?>>
        println()
        println("| Benchmark | Mode | Score (ms/op) | Error | gc.alloc.rate.norm (B/op) |")
        println("| :--- | :--- | ---: | ---: | ---: |")
        for (entry in entries) {
            val bench = (entry["benchmark"] as String).substringAfterLast('.')
            val mode = entry["mode"] as String
            @Suppress("UNCHECKED_CAST")
            val primary = entry["primaryMetric"] as Map<String, Any?>
            val score = (primary["score"] as Number).toDouble()
            val err = (primary["scoreError"] as? Number)?.toDouble() ?: Double.NaN
            val errStr = if (err.isNaN()) "N/A" else String.format("%.4f", err)
            @Suppress("UNCHECKED_CAST")
            val secondary = entry["secondaryMetrics"] as? Map<String, Map<String, Any?>>
            val allocNorm = (secondary?.get("·gc.alloc.rate.norm")?.get("score")
                ?: secondary?.get("gc.alloc.rate.norm")?.get("score")) as? Number
            val allocStr = if (allocNorm == null) "N/A" else String.format("%.1f", allocNorm.toDouble())
            println("| `$bench` | `$mode` | ${String.format("%.4f", score)} | ±$errStr | $allocStr |")
        }
        println()
    }
}

val fullJvmFlags = listOf("-Xms2g", "-Xmx2g", "-XX:+UseG1GC")

fun registerFullJmhTask(
    name: String,
    desc: String,
    benchmarkClass: String,
    mode: String,
    timeUnit: String,
    warmupTime: String,
    measurementTime: String,
    threads: Int,
    outputFileName: String,
) = tasks.register<JavaExec>(name) {
    group = "benchmark"
    description = desc
    dependsOn(tasks.named("classes"), buildTerrainWasm, buildPathfindWasm)
    classpath = sourceSets.main.get().runtimeClasspath
    mainClass.set("org.openjdk.jmh.Main")
    jvmArgs(
        fullJvmFlags + listOf(
            "-Dwasmcore.bench.terrain.wasm=${terrainWasmBinary.asFile.absolutePath}",
            "-Dwasmcore.bench.pathfind.wasm=${pathfindWasmBinary.asFile.absolutePath}",
        )
    )
    val jsonOutputFile = resultsDir.file(outputFileName).asFile
    args = listOf(
        benchmarkClass,
        "-f", "3",
        "-wi", "5", "-w", warmupTime,
        "-i", "8", "-r", measurementTime,
        "-t", threads.toString(),
        "-bm", mode,
        "-tu", timeUnit,
        "-prof", "gc",
        "-rf", "json",
        "-rff", jsonOutputFile.absolutePath,
    )
    doFirst {
        resultsDir.asFile.mkdirs()
    }
}

val jmhTerrainFull = registerFullJmhTask(
    name = "jmhTerrainFull",
    desc = "Publication-grade Terrain 3D JMH run (3 forks, 5x2s warmup, 8x2s measurement).",
    benchmarkClass = "dev.wasmcore.bench.TerrainBenchmark",
    mode = "avgt",
    timeUnit = "ms",
    warmupTime = "2s",
    measurementTime = "2s",
    threads = 1,
    outputFileName = "jmh-terrain-full.json",
)

val jmhPathfindFull = registerFullJmhTask(
    name = "jmhPathfindFull",
    desc = "Publication-grade A* 3D Pathfinding JMH run (3 forks, 5x2s warmup, 8x2s measurement).",
    benchmarkClass = "dev.wasmcore.bench.PathfindingBenchmark",
    mode = "avgt",
    timeUnit = "ms",
    warmupTime = "2s",
    measurementTime = "2s",
    threads = 1,
    outputFileName = "jmh-pathfind-full.json",
)

val jmhOverheadFull = registerFullJmhTask(
    name = "jmhOverheadFull",
    desc = "Publication-grade Call & Buffer Overhead microbenchmark (3 forks, 5x1s warmup, 8x1s measurement).",
    benchmarkClass = "dev.wasmcore.bench.OverheadBenchmark",
    mode = "avgt",
    timeUnit = "us",
    warmupTime = "1s",
    measurementTime = "1s",
    threads = 1,
    outputFileName = "jmh-overhead-full.json",
)

val maxPoolThreads = Runtime.getRuntime().availableProcessors().coerceAtMost(4).coerceAtLeast(1)

val jmhPoolFullT1 = registerFullJmhTask(
    name = "jmhPoolFullT1",
    desc = "Publication-grade WasmModulePool scaling benchmark (1 thread).",
    benchmarkClass = "dev.wasmcore.bench.PoolScalingBenchmark",
    mode = "thrpt",
    timeUnit = "s",
    warmupTime = "2s",
    measurementTime = "2s",
    threads = 1,
    outputFileName = "jmh-pool-t1-full.json",
)

val jmhPoolFullT2 = registerFullJmhTask(
    name = "jmhPoolFullT2",
    desc = "Publication-grade WasmModulePool scaling benchmark (2 threads).",
    benchmarkClass = "dev.wasmcore.bench.PoolScalingBenchmark",
    mode = "thrpt",
    timeUnit = "s",
    warmupTime = "2s",
    measurementTime = "2s",
    threads = 2.coerceAtMost(maxPoolThreads),
    outputFileName = "jmh-pool-t2-full.json",
)

val jmhPoolFullT4 = registerFullJmhTask(
    name = "jmhPoolFullT4",
    desc = "Publication-grade WasmModulePool scaling benchmark (min(4, cores) threads).",
    benchmarkClass = "dev.wasmcore.bench.PoolScalingBenchmark",
    mode = "thrpt",
    timeUnit = "s",
    warmupTime = "2s",
    measurementTime = "2s",
    threads = maxPoolThreads,
    outputFileName = "jmh-pool-t4-full.json",
)

jmhPoolFullT2.configure { mustRunAfter(jmhPoolFullT1) }
jmhPoolFullT4.configure { mustRunAfter(jmhPoolFullT2) }

val jmhPoolFull = tasks.register("jmhPoolFull") {
    group = "benchmark"
    description = "Runs WasmModulePool scaling benchmarks sequentially for 1, 2, and min(4, cores) threads."
    dependsOn(jmhPoolFullT1, jmhPoolFullT2, jmhPoolFullT4)
}

jmhPathfindFull.configure { mustRunAfter(jmhOverheadFull) }
jmhTerrainFull.configure { mustRunAfter(jmhPathfindFull) }
jmhPoolFullT1.configure { mustRunAfter(jmhTerrainFull) }

tasks.register("jmhAllFull") {
    group = "benchmark"
    description = "Runs all publication-grade JMH benchmark suites sequentially."
    dependsOn(jmhOverheadFull, jmhPathfindFull, jmhTerrainFull, jmhPoolFull)
}
