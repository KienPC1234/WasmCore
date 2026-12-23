<p align="center">
  <img src="java-lib/src/main/resources/assets/wasmcore/icon.png" alt="WasmCore project icon" width="128" height="128">
</p>

<h1 align="center">WasmCore</h1>

<p align="center"><strong>Run WebAssembly in Minecraft mods from Java 21.</strong></p>

<p align="center">
  Fabric · Quilt · NeoForge · Forge
</p>

<p align="center">
  <a href="#3-minute-quickstart">Quickstart</a> ·
  <a href="#try-the-fabric-demo">Fabric demo</a> ·
  <a href="#api-reference">API reference</a> ·
  <a href="#benchmarks">Benchmarks</a>
</p>

Load, call, and hot-reload WebAssembly modules from your mod. WasmCore bundles Wasmtime and the JNI bridge in a single library JAR.

- **Universal JAR (`wasmcore`):** works on **Fabric, Quilt, NeoForge, and Forge** (zero Minecraft or loader compile dependencies; also usable as a plain Java 21 library).
- **Native runtime:** Rust `cdylib` (`mc_wasm_runtime`) embedding [Wasmtime](https://wasmtime.dev) via JNI using opaque `long` handles.
- **Cross-platform:** release JAR bundles natives for `windows-x86_64`, `linux-x86_64`, `linux-aarch64`, `macos-x86_64`, and `macos-aarch64`.
- **Sandboxed:** per-call fuel budget, epoch-based wall-clock timeout, cooperative `cancel()`, linear-memory limits (`StoreLimits`), and `maxModuleBytes` compile limit.
- **Opt-in WASI Preview 1:** lightweight `wasi_snapshot_preview1` (`fd_write`, `fd_fdstat_get`, `random_get` via OS CSPRNG, `clock_time_get`, `clock_res_get`, `sched_yield`, `args_*`, `environ_*`, `proc_exit`) with capped stdout/stderr buffers and filesystem/network denied by default.
- **Typed failures:** every failure maps to a specific subclass of `WasmExecutionException` and never crashes the JVM.

---

## 3-minute Quickstart

### 1. Add the dependency (Gradle Kotlin DSL)

```kotlin
repositories {
    mavenLocal() // after `./gradlew :java-lib:publishToMavenLocal`
}

dependencies {
    implementation("dev.wasmcore:wasmcore:1.0.0")
}
```

### 2. Load a `.wasm` bundled inside your mod JAR

```java
import dev.wasmcore.*;
import java.nio.ByteBuffer;
import java.nio.file.Path;

// Log runtime diagnostics on startup (version, OS/arch, Wasmtime version, native path)
WasmRuntimeInfo info = WasmCore.runtimeInfo();

// Trusted compute preset: unlimited fuel (fast engine), 5s timeout, WASI disabled
try (WasmModule mod = WasmCore.loadResource(
        MyMod.class.getClassLoader(),
        "assets/mymod/wasm/compute.wasm",
        WasmModuleOptions.trustedCompute())) {

    int sum = mod.callInt("add", 10, 32);

    // Zero-intermediate-array direct ByteBuffer fast path
    ByteBuffer in = ByteBuffer.allocateDirect(16);
    ByteBuffer out = ByteBuffer.allocateDirect(64);
    in.put(new byte[]{1, 2, 3}).flip();
    int written = mod.callBytes("bytes_xor", in, out);
    out.flip();
}
```

### 3. Scale across worker threads with `WasmModulePool`

```java
WasmModuleOptions options = WasmModuleOptions.trustedCompute();
try (CompiledModule compiled = WasmCore.compileResource(
        MyMod.class.getClassLoader(),
        "assets/mymod/wasm/terrain.wasm",
        options);
     WasmModulePool pool = WasmModulePool.create(
             compiled,
             options,
             4)) {

    int height = pool.withModule(mod -> mod.callInt("sample_height", x, z));
    pool.withModuleVoid(mod -> mod.callVoid("reset_scratch"));
}
```

### 4. Hot-reload a file-backed module safely

```java
try (WasmModule mod = WasmCore.loadModule(
        Path.of("config/mymod/script.wasm"),
        WasmModuleOptions.sandboxed())) {

    WasmFunction tick = mod.resolveFunction("tick");
    tick.callVoid();

    // Compiles outside locks and swaps atomically; resolve functions again after reload.
    if (mod.hotReload()) {
        tick = mod.resolveFunction("tick");
    }
}
```

### 5. Sandboxed / WASI execution and typed errors

```java
WasiOptions wasi = WasiOptions.defaults()
        .withArgs(List.of("guest.wasm"))
        .withEnv("MODE", "prod")
        .withCaptureOutput(true)
        .withMaxOutputBytes(64 * 1024);

WasmModuleOptions options = WasmModuleOptions.sandboxed()
        .withHostFunction("env", "host_add", (a, b) -> a + b)
        .withWasi(wasi);

try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
    module.callVoid("_start");
    String stdout = module.drainStdoutUtf8();
} catch (WasmExitException e) {
    // guest called proc_exit(e.exitCode())
} catch (WasmFuelExhaustedException e) {
    // exceeded e.fuelLimit()
} catch (WasmTimeoutException e) {
    // exceeded e.timeoutMillis() ms
} catch (WasmCancelledException e) {
    // cancelled via module.cancel()
} catch (WasmHostException e) {
    // Java callback e.hostFunction() threw
} catch (WasmTrapException e) {
    // guest trap: e.kind(), e.functionName()
} catch (WasmLoadException e) {
    // unreadable/missing resource, invalid wasm, oversized input, or missing import
}
```

A failed call never corrupts the module: it stays usable and the next call starts with a fresh fuel budget and deadline.

---

## Try the Fabric demo

The [Fabric example](examples/fabric-mod/) launches a Minecraft 1.21.4 dev client. Open a single-player test world and enter `/wasmadd 10 32` in chat. The mod runs the WebAssembly export and prints `wasm add(10, 32) = 42`.

The example also includes `/wasmterrain` and `/wasmreload`. The [demo setup](examples/fabric-mod/README.md#usage) covers launching the client and installing the optional terrain module.

## API Reference

Only types in `dev.wasmcore` are public. `dev.wasmcore.internal.*` is internal and unsupported.

| Type / Method | Purpose |
| --- | --- |
| `WasmCore.loadModule(Path \| byte[])` | Load and instantiate a module (optional `WasmModuleOptions`). |
| `WasmCore.loadResource(ClassLoader, String)` | Load and instantiate a `.wasm` bundled on the classpath (optional `WasmModuleOptions`). Throws `WasmLoadException` if missing. |
| `WasmCore.compileModule(Path \| byte[])` | Compile into a reusable `CompiledModule`. Optional `WasmModuleOptions` select the fuel and debug modes, input size limit and cache directory. |
| `WasmCore.compileResource(ClassLoader, String)` | Compile a classpath `.wasm` resource once into a `CompiledModule`. |
| `WasmCore.runtimeInfo()` | Return immutable `WasmRuntimeInfo` (version, normalized OS/arch, Wasmtime version, extracted native library path). |
| `CompiledModule.newInstance([WasmModuleOptions])` | Instantiate independent modules with separate memory, globals, limits, and WASI output buffers. |
| `WasmModulePool.create(CompiledModule, WasmModuleOptions[, int])` | Thread-safe `AutoCloseable` pool for parallel worker workloads (`withModule`, `withModuleVoid`). |
| `WasmModule.resolveFunction(String)` | Pre-resolve a typed `WasmFunction` handle for repeated calls (re-resolve after `hotReload()`). |
| `WasmModule.callVoid`, `callInt`, `callLong`, `callDouble` | Typed calls supporting 0, 1, or 2 arguments (matching guest signatures). |
| `WasmModule.call(String, Object...)` | Generic call supporting mixed numeric types and multi-value results. |
| `WasmModule.callBytes(String, byte[])` / `(String, ByteBuffer, ByteBuffer)` | Bulk byte-buffer ABI `(i32, i32) -> i64` via `byte[]` or direct `ByteBuffer`s. |
| `WasmModule.readMemory`, `writeMemory`, `memorySizeBytes`, `allocate` | Direct guest linear-memory helpers (`wasmcore_alloc(i32) -> i32`). |
| `WasmModule.hasExport(String)`, `exports()`, `imports()` | Module introspection returning `WasmExport`, `WasmImport`, `WasmExternKind`. |
| `WasmModule.hotReload()` / `hotReload(byte[])` | Compile outside locks and atomically swap the instance behind the same handle. |
| `WasmModule.cancel()` | Thread-safe, non-blocking cancellation of an in-flight call (~10 ms latency while guest runs). |
| `WasmModule.lastConsumedFuel()` | Fuel units consumed by the most recent call (`0` when unlimited or before first call). |
| `WasmModule.drainStdout()`, `drainStderr()`, `*Utf8()` | Drain and clear captured WASI stdout/stderr buffers (empty if disabled). |
| `WasmModule.close()` | Idempotently unload the native instance and release host-callback references. |
| `WasmModuleOptions` | Immutable options with presets (`defaults()`, `trustedCompute()`, `sandboxed()`): `fuelLimit` (`10_000_000` or `withUnlimitedFuel()`), `memoryLimitBytes` (`256 MiB`, max `4 GiB`), `timeout` (`NO_TIMEOUT = 0`), `maxModuleBytes` (`64 MiB`), `cacheDirectory`, `hostFunctions`, `wasiOptions`. |
| `WasiOptions` | Immutable opt-in WASI config: `args`, `env`, `captureOutput` (`false`), `maxOutputBytes` (`64 KiB`), `allowClock` (`true`), `allowRandom` (`true`), `onStdout`, `onStderr`. |
| `HostFunctionBinding` | Factory methods: `of` (`(i32, i32) -> i32`), `ofLong` (`(i64, i64) -> i64`), `ofDouble` (`(f64, f64) -> f64`), `ofVoid` (`(i32, i32) -> ()`), `ofMemory` (`(WasmHostContext, i32, i32) -> i32`), `ofDynamic` (0..8 params, 0..4 results using `WasmValType` and `WasmDynamicHostFunction`). |
| `WasmHostContext` | Scoped memory access (`memorySizeBytes`, `readMemory`, `writeMemory`, `readString`, `writeString`) valid only during a `WasmHostFunctionWithMemory` or dynamic host callback. |

### Exception hierarchy

All runtime exceptions extend `WasmExecutionException` (unchecked):

| Exception | Extends | Trigger |
| --- | --- | --- |
| `WasmLoadException` | `WasmExecutionException` | Unreadable file, oversized input, invalid binary, missing import, initial memory over limit, or `start` trap. |
| `WasmTrapException` | `WasmExecutionException` | Guest trap with `kind()` (`TrapKind`) and `functionName()`. |
| `WasmFuelExhaustedException` | `WasmTrapException` | Fuel budget exceeded (`fuelLimit()`). |
| `WasmTimeoutException` | `WasmTrapException` | Wall-clock timeout exceeded (`timeoutMillis()`). |
| `WasmCancelledException` | `WasmTrapException` | Interrupted via `WasmModule.cancel()`. |
| `WasmExitException` | `WasmTrapException` | WASI guest called `proc_exit(code)` (`exitCode()`, `TrapKind.EXIT`). |
| `WasmHostException` | `WasmTrapException` | Java host callback threw (`hostFunction()`). |
| `WasmExecutionException` | `RuntimeException` | Missing export, signature mismatch, unknown handle, invalid arguments, or caught native panic. |

---

## Using WasmCore in a Fabric / Quilt / NeoForge / Forge mod

Depend on mod id `wasmcore` and use `mavenLocal()` (or your Maven repository) plus Jar-in-Jar bundling. See the standalone example projects at [examples/fabric-mod/](examples/fabric-mod/) and [examples/neoforge-mod/](examples/neoforge-mod/).

```bash
./gradlew :java-lib:publishToMavenLocal
```

| Loader | Metadata file |
| --- | --- |
| Fabric, Quilt | `fabric.mod.json` |
| NeoForge | `META-INF/neoforge.mods.toml` |
| Forge (1.20.x+) | `META-INF/mods.toml` |

---

## Host functions and Guest ABI

- **Host callbacks:** missing imports fail instantiation with `WasmLoadException`. Exceptions thrown inside callbacks trap the guest and surface as `WasmHostException`. Re-entrant calls back into the same `WasmModule` are rejected with `IllegalStateException`.
- **Byte-buffer ABI (`callBytes`):** guest exports `memory`, `wasmcore_alloc(len: i32) -> i32` (for non-empty input), and target `(ptr: i32, len: i32) -> i64` returning `(ptr << 32) | len`. Direct `ByteBuffer`s must be writable on output and non-heap. See [example-wasm/src/lib.rs](example-wasm/src/lib.rs).
- **WASI Preview 1 (`wasm32-wasip1`):** opt-in via `WasmModuleOptions.withWasi(...)`. Filesystem and network calls return `EBADF`/`ENOSYS`. See [example-wasi/src/main.rs](example-wasi/src/main.rs).
- **SIMD128 & determinism:** Guests can opt in to SIMD128 when compiling (`RUSTFLAGS="-C target-feature=+simd128"` for Rust, `-msimd128` for C/C++); note that older CPUs without the required host SIMD instructions may not support it cleanly. Avoid enabling `relaxed_simd` for deterministic workloads (worldgen, geology, physics), since floating-point results can vary across CPU architectures.
- **Debugging guest traps:** Traps automatically include a capped WebAssembly backtrace (`name` custom section when present). For unstripped debug `.wasm` builds, enable `WasmModuleOptions.withDebugInfo(true)` (uses an isolated debug engine and separate AOT cache entries).

---

## Build, test, and package

**Requirements:** JDK 21, Rust stable, and targets:

```bash
rustup target add wasm32-unknown-unknown wasm32-wasip1
```

```bash
# Local dev build (release native + fixtures + tests + verifyJar + jar)
./gradlew build

# Faster local iteration (release-fast profile: no LTO, parallel codegen)
./gradlew test -PfastNativeBuild=true

# Rust unit tests only (no JVM required)
cargo test --manifest-path rust-runtime/Cargo.toml

# Publish JAR + sources + javadoc to ~/.m2/repository
./gradlew :java-lib:publishToMavenLocal
```

CI packaging mode (pre-built natives staged in `java-lib/src/main/resources/natives/<os>-<arch>/`):

```bash
./gradlew jar -PskipCargoBuild=true
./gradlew verifyJar -PskipCargoBuild=true -PrequireAllNatives=true
./gradlew test -PskipCargoBuild=true
```

See [.github/workflows/build.yml](.github/workflows/build.yml) for the 5-platform build matrix and `v*` tag release workflow.

---

## Supported platforms

| Platform | Bundled resource path |
| --- | --- |
| `windows-x86_64` | `/natives/windows-x86_64/mc_wasm_runtime.dll` |
| `linux-x86_64` | `/natives/linux-x86_64/libmc_wasm_runtime.so` |
| `linux-aarch64` | `/natives/linux-aarch64/libmc_wasm_runtime.so` |
| `macos-x86_64` | `/natives/macos-x86_64/libmc_wasm_runtime.dylib` |
| `macos-aarch64` | `/natives/macos-aarch64/libmc_wasm_runtime.dylib` |

---

## Benchmarks

Full methodology and JMH commands live in [benchmarks/README.md](benchmarks/README.md).

Summary from `jmhQuick` and `jmhPathfindQuick` (JDK 21.0.9, Windows x86_64):

- **3D Terrain + Cave (`16 x 256 x 16`):** `wasmCoreDirectBuffer` with `+simd128` runs at **22.06 ms/op** (`491.9 B/op` alloc) vs `javaIdiomatic` **16.22 ms/op** (`65.9 KB/op` alloc). AOT disk cache cuts load time from **16.75 ms** to **1.28 ms** (~13x).
- **3D Voxel A\* (`32 x 16 x 32`, 16 mazes/op):** `wasmCoreUnlimitedFuel` runs at **16.31 ms/op** (`112.2 B/op` alloc) vs `javaIdiomatic` **29.91 ms/op** (`24.98 MB/op` alloc, ~1.83x faster with near-zero GC). `javaOptimized` (zero-allocation flat arrays) runs at **13.18 ms/op**.

---

## Repository layout

| Path | Contents |
| --- | --- |
| `rust-runtime/` | Wasmtime + JNI runtime (`mc_wasm_runtime`), AOT disk cache (`src/cache.rs`), and minimal WASI Preview 1 (`src/wasi.rs`). |
| `java-lib/` | Public Java 21 API, `NativeLoader`, multi-loader metadata, JUnit 6 tests. |
| `wasmcore-guest/` | Zero-dependency Rust helper crate for WasmCore's byte-buffer guest ABI (`export_allocator!`, `export_bytes!`). |
| `benchmarks/` | JMH benchmarks comparing Pure Java vs WasmCore on 3D terrain generation and 3D voxel A* pathfinding. |
| `example-wasm/` | Minimal Rust `wasm32-unknown-unknown` guest crate (`v1` / `v2` features). |
| `example-wasi/` | Minimal Rust `wasm32-wasip1` guest crate for WASI integration tests. |
| `examples/fabric-mod/` | Standalone Fabric example mod demonstrating `wasmcore` usage and Jar-in-Jar setup. |
| `examples/neoforge-mod/` | Standalone NeoForge example mod demonstrating dynamic host functions (`ofDynamic`) and hot reload. |
| `assets/icon/` | Source icons for Fabric/Quilt and Forge/NeoForge packaging. |
| `.github/workflows/build.yml` | Multi-platform CI build, JAR verification, and GitHub Release workflow. |
