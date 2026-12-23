# WasmCore

A standalone, pure-Java **library mod** that lets other Minecraft mods load, run and hot-reload WebAssembly (`.wasm`) modules safely, without any mod having to ship native libraries or write JNI.

- **Mod id:** `wasmcore` — one universal JAR for **Fabric, Quilt, NeoForge and Forge** (all Minecraft versions supporting Java 21+).
- **Java API:** `dev.wasmcore.WasmCore`, `WasmModule`, `CompiledModule`, `WasmModuleOptions`, `WasiOptions`, host-callback interfaces and typed exceptions — **no Minecraft, Fabric, Quilt, NeoForge or Forge compile dependencies**.
- **Native runtime:** a small Rust `cdylib` (`mc_wasm_runtime`) embedding [Wasmtime](https://wasmtime.dev) with only the Wasmtime features WasmCore needs, loaded through JNI with opaque handles.
- **Cross-platform:** the release JAR bundles native runtimes for `windows-x86_64`, `linux-x86_64`, `linux-aarch64`, `macos-x86_64` and `macos-aarch64`.
- **Sandboxed execution:** per-module fuel budgets, wall-clock timeouts, cooperative cancellation, linear-memory/table limits and a maximum module size bound runaway or malicious guests; failures become specific catchable exceptions and never crash the JVM.
- **Flexible loading:** from a file (path-based hot reload) or from memory (`byte[]`, for modules embedded in a mod JAR), plus **compile once → many independent instances** via `CompiledModule`.
- **Calls:** `callVoid`, `callInt` / `callLong` / `callDouble` (0, 1 or 2 arguments), a generic `call(name, Object... args)` for any combination of i32/i64/f32/f64 and multi-value results, byte-buffer calls through `byte[]` or direct `ByteBuffer`, `hasExport`, `exports()` / `imports()` introspection and linear-memory helpers (`readMemory`, `writeMemory`, `memorySizeBytes`, `allocate`).
- **Host functions:** guest imports can call back into Java with five signatures: `(i32,i32)->i32`, `(i64,i64)->i64`, `(f64,f64)->f64`, `(i32,i32)->()`, and a memory-aware `(i32,i32)->i32` callback that can read/write the calling guest's linear memory (`WasmHostContext`).
- **WASI (opt-in):** a built-in, sandboxed WASI Preview 1 subset (args, env, captured stdout/stderr, clocks, random, `proc_exit`; no filesystem) implemented directly on the linker, so `wasm32-wasip1` Rust programs run without pulling in the multi-megabyte `wasmtime-wasi` crate.

---

## Repository layout

| Path | What it is |
| --- | --- |
| `rust-runtime/` | Rust `cdylib` (crate `wasmcore-runtime`, library `mc_wasm_runtime`) wrapping Wasmtime and exporting JNI functions. `src/lib.rs` is the runtime + JNI bridge; `src/wasi.rs` is the minimal WASI Preview 1 host. |
| `java-lib/` | Pure Java 21 Gradle project (`:java-lib`). Public API, JNI loader, mod metadata for all four loaders, tests; packages classes + metadata + icons + natives into one JAR. |
| `example-wasm/` | Minimal Rust crate targeting `wasm32-unknown-unknown`, built in two variants (`v1`, `v2`) as fixtures for the integration tests. |
| `example-wasi/` | Small Rust `wasm32-wasip1` binary (stdout/stderr, args, env, HashMap, clocks, denied filesystem, `proc_exit`) used by the WASI tests. |
| `assets/icon/` | Mod icon sources: `WasmCore.png` (256×256, packaged into the JAR) plus `WasmCore.svg` and `WasmCore-transparent.svg`. |
| `.github/workflows/build.yml` | CI: Rust unit tests, native builds on 5 platforms, universal JAR assembly + verification, JUnit suite, GitHub Releases for `v*` tags. |
| `gradlew`, `gradlew.bat`, `gradle/` | Gradle 8.11.1 wrapper. |

---

## Requirements

- **JDK 21** (Gradle toolchain `21`).
- **Rust stable** with the `wasm32-unknown-unknown` and `wasm32-wasip1` targets for the example fixtures and tests:
  ```bash
  rustup target add wasm32-unknown-unknown wasm32-wasip1
  ```
- `cargo` and a JDK 21 (`JAVA_HOME`) available to Gradle.

---

## Build, test, package

### Local dev mode (default)

```bash
./gradlew build      # cargo build --release (host) -> copy native -> test -> verifyJar -> jar
./gradlew test       # builds native runtime + example fixtures, runs JUnit 5
./gradlew jar        # java-lib/build/libs/wasmcore-1.0.0.jar (host native included)
```

What happens in dev mode:

1. `cargoBuildNative` runs `cargo build --release` in `rust-runtime/` for the current host.
2. `copyNativeLibrary` copies the output (`mc_wasm_runtime.dll`, `libmc_wasm_runtime.so` or
   `libmc_wasm_runtime.dylib`) into `java-lib/src/main/resources/natives/<os>-<arch>/`.
3. `processResources` (which `jar`, `classes` and `test` all depend on) expands `${version}`
   in the loader metadata files and packages the natives and icons.
4. `buildExampleWasm`, `buildExampleWasmV2` and `buildExampleWasi` build the test fixtures;
   their paths are passed to JUnit via `-Dwasmcore.test.wasm.v1`, `-Dwasmcore.test.wasm.v2`
   and `-Dwasmcore.test.wasi`.

> **Fast Rust iterations:** the release profile uses thin LTO + one codegen unit, so
> linking the final crate takes a few minutes. For local development use
> `./gradlew build -PfastNativeBuild=true`, which builds the `release-fast` Cargo profile
> (same optimization level, no LTO, 16 codegen units) and links in seconds. Release/CI
> artifacts always come from the real `release` profile. `cargo test --manifest-path
> rust-runtime/Cargo.toml` runs the Rust-only unit tests (debug, no JVM).

### CI packaging mode (`-PskipCargoBuild=true`)

```bash
# Put pre-built libraries under java-lib/src/main/resources/natives/<os>-<arch>/ first.
./gradlew jar -PskipCargoBuild=true          # no cargo task is registered for the native runtime
./gradlew verifyJar -PskipCargoBuild=true -PrequireAllNatives=true
./gradlew test -PskipCargoBuild=true         # still builds the example fixtures (needed by the JUnit tests)
```

- `-PskipCargoBuild=true` skips the `cargo build --release` of `rust-runtime/` entirely and
  packages whatever files already exist in `src/main/resources/natives/`. This is how CI
  combines the five platform artifacts into one universal JAR.
- `-PrequireAllNatives=true` makes `verifyJar` require all five native libraries instead of
  only the host one.

`java-lib/src/main/resources/natives/` is a generated/staging directory and is listed in
`.gitignore`; the packaged JAR contains its contents.

### `verifyJar` (runs as part of `check` / `build`)

`verifyJar` opens the built `wasmcore-<version>.jar` and asserts:

1. `fabric.mod.json`, `META-INF/neoforge.mods.toml` and `META-INF/mods.toml` exist, contain
   the resolved project version and no unexpanded `${version}` placeholder.
2. `fabric.mod.json` parses as JSON (`groovy.json.JsonSlurper`) and has the expected fields
   (`schemaVersion: 1`, `id: wasmcore`, resolved `version`, `name: WasmCore`, `license: MIT`,
   `environment: "*"`, `icon: assets/wasmcore/icon.png`, `custom.modmenu.badges` containing
   `library`, no `entrypoints`).
3. Both TOML files are parsed with a real TOML parser (`org.tomlj:tomlj`, a build-script
   dependency of `java-lib`) with zero parse errors, and contain `modLoader = "lowcodefml"`,
   `loaderVersion = "[1,)"`, `license = "MIT"`, exactly one `[[mods]]` entry with
   `modId = "wasmcore"`, the resolved `version`, `displayName = "WasmCore"`,
   `logoFile = "wasmcore.png"` and a description.
4. `META-INF/MANIFEST.MF` contains `Automatic-Module-Name: dev.wasmcore`,
   `Implementation-Title: WasmCore`, `Implementation-Version: <version>` and `FMLModType: MOD`.
5. Both icons (`assets/wasmcore/icon.png` for Fabric/Quilt/ModMenu and `wasmcore.png` for
   Forge/NeoForge `logoFile`) exist and are valid square PNGs (PNG signature + IHDR dimensions).
6. The JAR contains the native library for the build host (or all five with
   `-PrequireAllNatives=true`).

The JAR is **reproducible**: entries are written in a stable order with fixed timestamps, so
identical inputs produce a byte-identical archive (verified by building twice and comparing
SHA-256).

---

## Universal JAR contents

`java-lib/build/libs/wasmcore-1.0.0.jar`:

```
dev/wasmcore/...                              public API + internal loader/bindings
assets/wasmcore/icon.png                      mod icon for Fabric/Quilt (and ModMenu)
wasmcore.png                                  mod logo for Forge/NeoForge (logoFile)
natives/windows-x86_64/mc_wasm_runtime.dll
natives/linux-x86_64/libmc_wasm_runtime.so
natives/linux-aarch64/libmc_wasm_runtime.so
natives/macos-x86_64/libmc_wasm_runtime.dylib
natives/macos-aarch64/libmc_wasm_runtime.dylib
fabric.mod.json                               Fabric + Quilt metadata (mod id: wasmcore)
META-INF/neoforge.mods.toml                   NeoForge metadata (mod id: wasmcore)
META-INF/mods.toml                            Forge metadata (mod id: wasmcore)
META-INF/MANIFEST.MF
```

Manifest attributes:

| Attribute | Value |
| --- | --- |
| `Automatic-Module-Name` | `dev.wasmcore` (clean JPMS resolution on Forge/NeoForge) |
| `Implementation-Title` | `WasmCore` |
| `Implementation-Version` | Gradle `project.version` (`1.0.0` currently) |
| `FMLModType` | `MOD` |

In local dev mode the JAR only contains the native library for the host platform (3.87 MB).
The CI `package-jar` job downloads all five native artifacts and builds the complete
universal JAR (about 19–20 MB, since the natives are stored compressed).

### Native size and performance optimizations

- **Trimmed Wasmtime features** (`rust-runtime/Cargo.toml`): WasmCore enables only `anyhow`,
  `cranelift`, `runtime`, `std` and `wat`. Wasmtime's defaults additionally pull in
  component-model, async, GC, threads, stack-switching, caching, profiling, backtraces,
  demangling, coredumps and debug builtins, which bloat every native library and slow builds.
- **Built-in minimal WASI** (`rust-runtime/src/wasi.rs`) instead of the `wasmtime-wasi`
  crate, which would force Wasmtime's `component-model` + `async` features and several extra
  megabytes into every native; the built-in host adds only a few hundred KB.
- **Release profile:** `strip = true` (debug info and non-exported symbols removed; JNI
  exports remain in the dynamic symbol table), `lto = "thin"`, `codegen-units = 1`.
- **Measured on Windows x86_64** (same machine, same toolchain):

  | Native build | `mc_wasm_runtime.dll` |
  | --- | --- |
  | Wasmtime default features | 12.94 MB |
  | Trimmed features + full feature set (current) | **11.15 MB** (−14%) |

- **Reproducible JAR** (stable entry order + fixed timestamps).

---

## Quick start (Java API)

```java
import dev.wasmcore.CompiledModule;
import dev.wasmcore.WasiOptions;
import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmExecutionException;
import dev.wasmcore.WasmModule;
import dev.wasmcore.WasmModuleOptions;
import dev.wasmcore.WasmTimeoutException;

import java.nio.ByteBuffer;
import java.nio.file.Path;
import java.time.Duration;
import java.util.List;
import java.util.Map;

// Per-module limits + Java host functions the guest may import.
WasmModuleOptions options = WasmModuleOptions.defaults()
        .withFuelLimit(2_000_000)
        .withTimeout(Duration.ofMillis(500))
        .withMemoryLimitBytes(64L * 1024 * 1024)
        .withMaxModuleBytes(16L * 1024 * 1024)
        .withHostFunction("env", "host_add", (a, b) -> a + b)
        .withLongHostFunction("env", "host_mul64", (a, b) -> a * b)
        .withMemoryHostFunction("env", "log", (memory, ptr, len) -> {
            System.out.println(memory.readString(ptr, len));
            return len;
        });

try (WasmModule module = WasmCore.loadModule(Path.of("example.wasm"))) {
    int sum = module.callInt("add", 10, 32);                  // 42
    int one = module.callInt("inc", 41);                      // (i32) -> i32
    module.callVoid("reset");                                 // () -> ()
    long product = module.callLong("mul_i64", 6L, 7L);        // 42
    double midpoint = module.callDouble("mid_f64", 2.0, 5.0); // 3.5

    // Generic call: any arity, mixed i32/i64/f32/f64 values, multi-value results.
    Object[] results = module.call("swap", 1, 2L, 3.0f, 4.5d);            // e.g. [4.5, 2L]
    long total = (Long) module.call("sum_mixed", 40, 2L)[0];              // 42L

    // Introspection: exports/imports with kinds and full signatures.
    module.exports().forEach(e -> System.out.println(e.name() + " : " + e.signature()));
    boolean hasAdd = module.hasExport("add");

    byte[] out = module.callBytes("bytes_xor", input);        // bulk data via byte[]
    int written = module.callBytes("bytes_xor", directIn, directOut); // direct ByteBuffer

    // Linear-memory helpers for custom ABIs (strings, structs, ...).
    int ptr = module.allocate(64);
    module.writeMemory(ptr, "hello".getBytes());
    byte[] back = module.readMemory(ptr, 5);

    module.hotReload();                                       // same handle, new binary from disk

    try {
        module.callInt("spin_forever", 0, 0);
    } catch (WasmTimeoutException e) {                        // or WasmFuelExhaustedException
        // "WebAssembly execution timed out ..."; the module is still usable.
    }
}

// Run a standard wasm32-wasip1 program (sandboxed WASI Preview 1 subset):
WasiOptions wasi = WasiOptions.defaults()
        .withArgs(List.of("guest.wasm", "--flag"))
        .withEnv(Map.of("MODE", "sandboxed"))
        .withCaptureOutput(true);
try (WasmModule module = WasmCore.loadModule(Path.of("guest-wasi.wasm"),
        WasmModuleOptions.defaults().withWasi(wasi))) {
    module.callVoid("_start");
    String stdout = module.drainStdoutUtf8();                 // captured & capped output
}

// Compile once, instantiate many independent instances without recompiling:
try (CompiledModule compiled = WasmCore.compileModule(wasmBytes)) {
    try (WasmModule a = compiled.newInstance(options);
         WasmModule b = compiled.newInstance(options)) {
        // separate memory/globals, can run concurrently on different threads
    }
}
```

### Public API

| Type / method | Purpose |
| --- | --- |
| `WasmCore.loadModule(Path)` / `loadModule(Path, WasmModuleOptions)` | Reads the file, compiles and instantiates it. File-backed modules support `hotReload()` from the same path. |
| `WasmCore.loadModule(byte[])` / `loadModule(byte[], WasmModuleOptions)` | Loads a module from memory (for example a resource inside a mod JAR). No path: use `hotReload(byte[])`. |
| `WasmCore.compileModule(Path \| byte[])` (+ `WasmModuleOptions` overloads) | Compiles once into a `CompiledModule`; compile-time options only use `maxModuleBytes`. |
| `CompiledModule.newInstance()` / `newInstance(WasmModuleOptions)` | Creates a fresh, independent `WasmModule` (own memory, globals, limits, host bindings, WASI state) from the compiled module without recompiling. |
| `CompiledModule.close()`, `isClosed()`, `handle()` | Releases the compiled handle; existing instances keep working. |
| `WasmModule.callVoid(String)` | Calls an exported `() -> ()` function. |
| `WasmModule.callInt(String)` / `(String, int)` / `(String, int, int)` | Calls exported `() -> i32`, `(i32) -> i32` and `(i32, i32) -> i32` functions. |
| `WasmModule.callLong(String)` / `(String, long)` / `(String, long, long)` | Calls exported `() -> i64`, `(i64) -> i64` and `(i64, i64) -> i64` functions. |
| `WasmModule.callDouble(String)` / `(String, double)` / `(String, double, double)` | Calls exported `() -> f64`, `(f64) -> f64` and `(f64, f64) -> f64` functions. |
| `WasmModule.call(String, Object...)` | Generic dynamic call: any arity, arguments boxed as `Integer` (i32), `Long` (i64), `Float` (f32), `Double` (f64); returns boxed results in declaration order (empty array for void), including multi-value results. |
| `WasmModule.callBytes(String, byte[])` | Calls a byte-buffer export `(i32, i32) -> i64`, returning the output as a new `byte[]`. |
| `WasmModule.callBytes(String, ByteBuffer, ByteBuffer)` | Same guest ABI using direct `ByteBuffer`s (no intermediate arrays); returns bytes written and advances the output position. |
| `WasmModule.readMemory(int offset, int length)` | Copies bytes out of the exported `memory` (bounds-checked). |
| `WasmModule.writeMemory(int offset, byte[] data)` | Copies bytes into the exported `memory` (bounds-checked). |
| `WasmModule.memorySizeBytes()` | Current linear-memory size in bytes. |
| `WasmModule.allocate(int size)` | Calls the guest's `wasmcore_alloc(size) -> ptr` allocator (for custom ABIs with `writeMemory`/`readMemory`). |
| `WasmModule.hasExport(String)` | Whether the current instance exports a function/memory with this name. |
| `WasmModule.exports()` / `imports()` | Immutable, sorted lists of `WasmExport(name, kind, signature)` / `WasmImport(module, name, kind, signature)`; `WasmExternKind` is `FUNCTION`, `MEMORY`, `TABLE`, `GLOBAL` or `OTHER`. Reflects hot reloads. |
| `WasmModule.drainStdout()` / `drainStderr()` / `drainStdoutUtf8()` / `drainStderrUtf8()` | Drains captured WASI stdout/stderr bytes (or UTF-8 text); draining clears the buffer. |
| `WasmModule.hotReload()` | Re-reads the module file and atomically swaps the instance behind the same handle, re-applying options, host bindings and WASI config. Waits for in-flight calls on that module. Returns `false` if the handle is no longer loaded; throws `WasmLoadException` (leaving the old instance running) if the new bytes are invalid. Only for file-backed modules. |
| `WasmModule.hotReload(byte[] wasmBytes)` | Same atomic swap with bytes supplied in memory; works for file-backed and in-memory modules. |
| `WasmModule.cancel()` | Thread-safe, non-blocking request to cancel the call currently running on this module; the call fails with `WasmCancelledException` within ~10 ms. |
| `WasmModule.close()` | Unloads the native instance and releases host-callback references. Idempotent. |
| `WasmModule.options()`, `isClosed()`, `handle()`, `path()` | Introspection; `path()` returns `Optional<Path>` (empty for in-memory modules). |
| `WasmModuleOptions` | Immutable module options: `defaults()`, `withFuelLimit`, `withTimeout(Duration)`, `withTimeoutMillis`, `withMemoryLimitBytes`, `withMaxModuleBytes`, `withHostFunction`, `withLongHostFunction`, `withDoubleHostFunction`, `withVoidHostFunction`, `withMemoryHostFunction`, `withWasi(WasiOptions)`, plus matching getters. Constants: `DEFAULT_FUEL_LIMIT` (10,000,000), `DEFAULT_MEMORY_LIMIT_BYTES` (256 MiB), `MAX_MEMORY_LIMIT_BYTES` (4 GiB), `DEFAULT_MAX_MODULE_BYTES` (64 MiB), `NO_TIMEOUT` (0). Re-applied on hot reload. |
| `WasmHostFunction` / `WasmHostFunctionLong` / `WasmHostFunctionDouble` / `WasmHostFunctionVoid` / `WasmHostFunctionWithMemory` | Functional callback interfaces for guest imports: `(i32,i32)->i32`, `(i64,i64)->i64`, `(f64,f64)->f64`, `(i32,i32)->void`, `(WasmHostContext,i32,i32)->i32`. |
| `WasmHostContext` | Linear-memory view (read/write bytes and UTF-8 strings, memory size) passed to memory-aware host callbacks; valid only during that callback on the calling thread. |
| `HostFunctionBinding` | Immutable binding (`module()`, `name()`, `kind()`, `function()`); factories `of`, `ofLong`, `ofDouble`, `ofVoid`, `ofMemory`; `Kind` enumerates the five signatures. |
| `WasiOptions` | Immutable WASI config: `defaults()`, `withArgs`/`withArg`, `withEnv`, `withCaptureOutput(boolean)`, `withMaxOutputBytes(int)`, `withAllowClock(boolean)`, `withAllowRandom(boolean)` + getters; `DEFAULT_MAX_OUTPUT_BYTES` (64 KiB). |
| `WasmExecutionException` | Base class for every failure reported by WasmCore. |
| `WasmLoadException` | Read/compile/instantiate failures: unreadable file, input over `maxModuleBytes`, invalid or truncated WASM, missing/unsupported import, initial memory over the limit, trap in a `start` function. |
| `WasmTrapException` | Guest trap: `kind()` returns a `TrapKind`, `functionName()` the export that was called. |
| `WasmFuelExhaustedException` | Subclass of `WasmTrapException` (`kind() == FUEL_EXHAUSTED`) with `fuelLimit()`. |
| `WasmTimeoutException` | Subclass of `WasmTrapException` (`kind() == TIMEOUT`) with `timeoutMillis()`. |
| `WasmCancelledException` | Subclass of `WasmTrapException` (`kind() == CANCELLED`). |
| `WasmHostException` | Subclass of `WasmTrapException` (`kind() == HOST_FUNCTION`) with `hostFunction()`; thrown when a Java host callback throws. |
| `WasmExitException` | Subclass of `WasmTrapException` (`kind() == EXIT`) with `exitCode()`; thrown when a WASI guest calls `proc_exit(code)`. |
| `WasmTrapException.TrapKind` | `UNREACHABLE`, `INTEGER_DIVIDE_BY_ZERO`, `INTEGER_OVERFLOW`, `INVALID_CONVERSION`, `OUT_OF_BOUNDS_MEMORY`, `OUT_OF_BOUNDS_TABLE`, `UNINITIALIZED_ELEMENT`, `INDIRECT_CALL_TYPE_MISMATCH`, `STACK_EXHAUSTED`, `UNALIGNED_ATOMIC`, `OUT_OF_MEMORY`, `FUEL_EXHAUSTED`, `TIMEOUT`, `CANCELLED`, `HOST_FUNCTION`, `EXIT`, `OTHER`. |
| `WasmExport` / `WasmImport` / `WasmExternKind` | Value types returned by `exports()` / `imports()`. |

After `close()`, every other method throws `IllegalStateException`. Using anything other than
the public types above is unsupported (`dev.wasmcore.internal.*` is internal).

### Exception taxonomy

All failures thrown by WasmCore extend `WasmExecutionException`:

```
WasmExecutionException
├── WasmLoadException                  invalid/unreadable module, too large, missing import, initial memory over limit, start trap
└── WasmTrapException                  guest trap, with kind() + functionName()
    ├── WasmFuelExhaustedException     fuelLimit()
    ├── WasmTimeoutException           timeoutMillis()
    ├── WasmCancelledException
    ├── WasmHostException              hostFunction() e.g. "env.host_add"
    └── WasmExitException              exitCode() from WASI proc_exit
```

The base `WasmExecutionException` itself is thrown for remaining cases: missing exports or
wrong exported signatures, unknown/unloaded handles, invalid arguments (for example
out-of-bounds memory helpers, a too-small direct output buffer or mismatched generic-call
arguments) and native-level failures (including caught native panics). Messages always carry
the readable details; the subclass/`kind()` lets callers branch without string matching.

### Limits, timeouts, cancellation and re-entrancy

| Control | Option | Default | Enforcement | Failure |
| --- | --- | --- | --- | --- |
| Executed instructions | `withFuelLimit(long)` | 10,000,000 fuel units per call | Wasmtime fuel; refilled before every call | `WasmFuelExhaustedException` (`TrapKind.FUEL_EXHAUSTED`) |
| Wall-clock time | `withTimeout(Duration)` / `withTimeoutMillis(long)` | none (`NO_TIMEOUT`) | Wasmtime epoch interruption, 10 ms ticker; deadline is per call | `WasmTimeoutException` (`TrapKind.TIMEOUT`) |
| Cooperative cancel | `WasmModule.cancel()` | — | cancellation flag checked by the same epoch callback; flag reset at the next call | `WasmCancelledException` (`TrapKind.CANCELLED`) |
| Linear memory | `withMemoryLimitBytes(long)` | 256 MiB | `StoreLimits` limiter on the store; applies to initial memory and `memory.grow` | load: `WasmLoadException`; growth: `WasmTrapException` (`TrapKind.OUT_OF_MEMORY`) |
| Module input size | `withMaxModuleBytes(long)` | 64 MiB | checked before compilation (host compile work is not covered by fuel/epoch) | `WasmLoadException` ("module is too large ...") |
| Tables / instances | fixed | 100,000 table elements, 8 tables, 4 memories, 2 instances | same `StoreLimits` limiter | `WasmTrapException` (`TrapKind.OUT_OF_MEMORY` / `OUT_OF_BOUNDS_TABLE`) |
| WASI stdout/stderr | `WasiOptions.withMaxOutputBytes(int)` | 64 KiB per stream | captured bytes beyond the cap are dropped | buffer stops growing; `drainStdout()` returns at most the cap |

- Timeouts and cancellation are only noticed while guest code is executing (at loop
  back-edges / function entries); a Java host callback that blocks is not interrupted. They
  are noticed within roughly one 10 ms tick of the deadline/request.
- None of these failures corrupts the module: it remains usable and the next call starts
  with a fresh fuel budget, deadline and cleared cancellation flag.
- **Re-entrancy:** a host callback runs on the thread executing its module. Calling back
  into the *same* `WasmModule` (call / `hotReload` / `close`) from inside its own host
  function is rejected with `IllegalStateException` (surfacing as `WasmHostException` from
  the outer call) instead of deadlocking. Calling a *different* module from a host function
  is supported, and so is `cancel()` on the same module (it cancels the current call once
  the callback returns to the guest).
- **Handle lease:** the native handle table stores `Arc<InstanceSlot>`. A call or a blocked
  host function only holds the instance lock of its own module, so `load`, `unload`,
  `reload`, `cancel` and calls involving *other* modules never wait for it. `hotReload`
  waits for in-flight calls of its own module and then swaps atomically; `close` unloads
  immediately and the instance is dropped when its last in-flight call finishes.
- **Parallelism:** calls on one `WasmModule` are serialized by its instance lock (Wasmtime
  stores need `&mut`). Create several instances from one `CompiledModule` to run the same
  guest code in parallel; each instance has independent memory, globals, limits and WASI state.

### Host functions (Java callbacks)

A guest can import host functions in five shapes; bind each with the matching
`WasmModuleOptions.with...HostFunction(...)` method (or a `HostFunctionBinding`):

| Guest import signature | Options method | Binding factory | Java interface |
| --- | --- | --- | --- |
| `(i32, i32) -> i32` | `withHostFunction` | `HostFunctionBinding.of` | `WasmHostFunction` |
| `(i64, i64) -> i64` | `withLongHostFunction` | `HostFunctionBinding.ofLong` | `WasmHostFunctionLong` |
| `(f64, f64) -> f64` | `withDoubleHostFunction` | `HostFunctionBinding.ofDouble` | `WasmHostFunctionDouble` |
| `(i32, i32) -> ()` | `withVoidHostFunction` | `HostFunctionBinding.ofVoid` | `WasmHostFunctionVoid` |
| `(i32, i32) -> i32` + memory access | `withMemoryHostFunction` | `HostFunctionBinding.ofMemory` | `WasmHostFunctionWithMemory` |

```java
WasmModuleOptions options = WasmModuleOptions.defaults()
        .withHostFunction("env", "host_add", (a, b) -> a + b)
        .withLongHostFunction("env", "host_mul64", (a, b) -> a * b)
        .withDoubleHostFunction("env", "host_mix", (a, b) -> (a + b) / 2.0)
        .withVoidHostFunction("env", "host_note", (a, b) -> log(a, b))
        .withMemoryHostFunction("env", "host_log", (memory, ptr, len) -> {
            String text = memory.readString(ptr, len);       // reads the calling guest's memory
            memory.writeString(ptr + 64, "reply:" + text);    // writes back into guest memory
            return text.length();
        });
try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
    int r = module.callInt("call_host_add", 20, 22);          // host_add(20, 22) -> 42
    long m = module.callLong("call_host_mul64", 6L, 7L);      // host_mul64(6, 7) -> 42
}
```

```wat
(module
  (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
  (import "env" "host_log" (func $host_log (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (func (export "call_host_add") (param i32 i32) (result i32)
    local.get 0 local.get 1 call $host_add)
  (func (export "call_host_log") (param i32 i32) (result i32)
    local.get 0 local.get 1 call $host_log))
```

How it behaves:

- On the native side each binding is registered on the Wasmtime `Linker` with
  `Linker::func_wrap`; the closure owns a JNI global reference to the callback. Invocations
  attach the current thread to the JVM (already attached, so cheap and non-detaching), call
  the matching `invoke(...)` method, and return the result to the guest.
- **Memory-aware callbacks** receive a `WasmHostContext` that can read/write the caller's
  exported `memory` (`readMemory`, `writeMemory`, `readString`, `writeString`,
  `memorySizeBytes`) while guest execution is suspended. The context is only valid on the
  calling thread for the duration of the callback; using it later throws a
  `WasmExecutionException`. A module that imports a memory-aware host function must export
  its linear memory as `memory` (otherwise the call fails with a `WasmHostException`).
- **Exceptions**: if the callback throws, its `toString()` is captured, the pending Java
  exception is cleared, the guest call traps, and the outer Java call throws
  `WasmHostException` with `hostFunction()` (for example `"env.host_add"`), `functionName()`
  and a message containing the exception text. The module stays usable.
- **Missing imports**: a module import without a matching binding (or with a different
  signature) fails to load with a `WasmLoadException` naming the unknown import. Imports are
  not exports, so `hasExport("host_add")` is `false` for an import; `imports()` lists them
  with their signatures.
- **Hot reload**: both `hotReload()` and `hotReload(byte[])` re-apply the same
  `WasmModuleOptions` (limits, timeout, memory limit, size limit, host bindings and WASI).
- **Concurrency**: one callback instance may be invoked from multiple threads if different
  modules use it; calls on the same module are serialized.

### WASI (opt-in, built-in minimal Preview 1)

WASI is **disabled by default** (modules importing `wasi_snapshot_preview1` fail to load
unless enabled). Enable it per module with `WasmModuleOptions.withWasi(WasiOptions)`:

```java
WasiOptions wasi = WasiOptions.defaults()
        .withArgs(List.of("guest.wasm", "--flag"))
        .withEnv(Map.of("MODE", "sandboxed"))
        .withCaptureOutput(true)               // default: stdout/stderr are discarded
        .withMaxOutputBytes(64 * 1024)         // default cap per stream
        .withAllowClock(true)                  // default: true
        .withAllowRandom(true);                // default: true
WasmModuleOptions options = WasmModuleOptions.defaults().withWasi(wasi);
try (WasmModule module = WasmCore.loadModule(Path.of("guest-wasi.wasm"), options)) {
    module.callVoid("_start");
    String stdout = module.drainStdoutUtf8();  // draining clears the buffer
    String stderr = module.drainStderrUtf8();
}
```

- Implemented directly in `rust-runtime/src/wasi.rs` (not `wasmtime-wasi`), so it adds only a
  few hundred KB instead of several megabytes and keeps Wasmtime's component-model/async
  features disabled.
- **Supported:** `args_get` / `args_sizes_get`, `environ_get` / `environ_sizes_get`,
  `fd_write` / `fd_read` / `fd_close` / `fd_seek` / `fd_fdstat_get` for stdio (stdout=1,
  stderr=2; stdin reads return end-of-file), `clock_time_get` / `clock_res_get` (realtime +
  monotonic when `allowClock`), `random_get` (when `allowRandom`), `sched_yield`, `proc_exit`.
- **Denied:** filesystem and network operations (no preopened directories; calls return
  `EBADF` / `ENOSYS`), so guests cannot touch host files.
- `proc_exit(code)` never terminates the JVM: it unwinds the guest call and throws
  `WasmExitException` with `exitCode()` and `kind() == TrapKind.EXIT`; the module stays
  usable.
- Captured stdout/stderr are stored per instance (capped at `maxOutputBytes`), drained with
  `drainStdout()` / `drainStderr()` (bytes) or `drainStdoutUtf8()` / `drainStderrUtf8()`,
  and cleared on `hotReload`.
- `example-wasi/` is a real `wasm32-wasip1` Rust binary that exercises all of this (stdout,
  stderr, args, env, HashMap, realtime/monotonic clocks, denied filesystem, `proc_exit`).

### Direct ByteBuffer bulk calls

`callBytes(String, ByteBuffer, ByteBuffer)` uses the same guest ABI as the `byte[]`
overload (see below) but JNI hands the native runtime the buffers' memory addresses
(`GetDirectBufferAddress` / `GetDirectBufferCapacity`), so bulk data goes straight between
Java direct buffers and guest linear memory — no intermediate `byte[]` or native `Vec`.

```java
ByteBuffer input = ByteBuffer.allocateDirect(64 * 1024);
// ... fill input, flip() ...
ByteBuffer output = ByteBuffer.allocateDirect(64 * 1024 + 16);
int written = module.callBytes("bytes_xor", input, output);
// output.position() has advanced by `written`
```

- Both buffers must be **direct** (`ByteBuffer.allocateDirect`); heap buffers are rejected
  with `IllegalArgumentException`. The output buffer must be writable (a read-only direct
  buffer is accepted as input).
- `input.position() .. input.limit()` is read; the input position/limit are not modified.
- The result is written at `output.position()`; on success `output.position()` advances by
  the number of bytes written. If the guest's output does not fit in `output.remaining()`, a
  `WasmExecutionException` ("output buffer is too small ...") is thrown and the output
  position is left unchanged.
- Passing the same buffer as input and output works: the native side detects overlapping
  regions and stages the input before writing the output.
- Zero-capacity direct buffers are valid, and empty input skips the guest allocator.

### Typed calls, generic calls and introspection

| Method | Guest signature | Notes |
| --- | --- | --- |
| `callVoid(name)` | `() -> ()` | |
| `callInt(name)` / `callInt(name, int)` / `callInt(name, int, int)` | `() -> i32`, `(i32) -> i32`, `(i32, i32) -> i32` | |
| `callLong(name)` / `callLong(name, long)` / `callLong(name, long, long)` | `() -> i64`, `(i64) -> i64`, `(i64, i64) -> i64` | |
| `callDouble(name)` / `callDouble(name, double)` / `callDouble(name, double, double)` | `() -> f64`, `(f64) -> f64`, `(f64, f64) -> f64` | |
| `call(name, Object... args)` | any combination of `i32`, `i64`, `f32`, `f64` parameters and results | generic; boxed `Integer`/`Long`/`Float`/`Double`; multi-value results returned in order |
| `callBytes(name, byte[])` / `callBytes(name, ByteBuffer, ByteBuffer)` | `(i32, i32) -> i64` | byte-buffer ABI |
| `hasExport(name)` | — | true for exported functions and memory (`"memory"`); reflects hot reloads |
| `exports()` / `imports()` | — | `WasmExport` / `WasmImport` lists with kind and signature, sorted by name (exports) or module+name (imports) |

Examples of the generic call and introspection output:

```java
Object[] results = module.call("swap", 1, 2L, 3.0f, 4.5d);  // guest: (i32,i64,f32,f64) -> (f64,i64)
// results == new Object[] { 4.5d, 2L }

module.exports(); // [WasmExport("add", FUNCTION, "(i32, i32) -> i32"), WasmExport("memory", MEMORY, "min=1 pages, max=unbounded"), ...]
module.imports(); // [WasmImport("env", "host_add", FUNCTION, "(i32, i32) -> i32"), ...]
```

- A missing export or a mismatched signature on a typed call throws `WasmExecutionException`
  naming the export and the expected signature.
- `call(...)` validates argument count and types against the export's signature before
  execution (e.g. `export 'sum_mixed' has signature (i32, i64) -> i64, but argument 0 has
  type i64 (expected i32)`), rejects unsupported value types (only i32/i64/f32/f64 are
  supported) and rejects Java arguments other than `Integer`, `Long`, `Float`, `Double`
  with `IllegalArgumentException`. Traps, fuel/time limits, cancellation and host-function
  failures are classified exactly like the typed methods.
- Introspection signatures use the same notation: `(i32, i32) -> i32`, `() -> ()`,
  multi-value `(i32, i64) -> (f64, i64)`; memory/table/global entries get short type
  descriptions such as `min=1 pages, max=unbounded`.

### Linear-memory helpers (custom ABIs)

For guests that do not follow the fixed `callBytes` ABI, WasmCore exposes the module's
exported linear memory directly:

| Method | Behaviour |
| --- | --- |
| `memorySizeBytes()` | Current size of the exported `memory` in bytes. |
| `readMemory(int offset, int length)` | Copies `length` bytes from the wasm pointer `offset` into a new array; out-of-bounds ranges throw `WasmExecutionException`. |
| `writeMemory(int offset, byte[] data)` | Copies `data` to the wasm pointer `offset`; out-of-bounds ranges throw `WasmExecutionException`. |
| `allocate(int size)` | Calls the guest's `wasmcore_alloc(size) -> ptr` allocator (fuel/timeout/typed exceptions apply). |

Offsets are wasm pointers (unsigned 32-bit addresses), so pointers above 2 GiB may appear
negative as Java `int`s. Typical use: `int ptr = module.allocate(len); module.writeMemory(ptr, bytes); module.callInt("process", ptr, len); byte[] out = module.readMemory(resultPtr, resultLen);`.

### Byte-buffer ABI (`callBytes`)

1. The module exports linear memory as `memory`.
2. For non-empty input the module exports `wasmcore_alloc(len: i32) -> i32` returning a pointer
   to `len` writable bytes. The host copies the input there (bounds-checked against linear memory).
3. The called export has signature `(ptr: i32, len: i32) -> i64`. It returns a packed descriptor

   ```
   (ptr as u32 as u64) << 32 | (len as u32 as u64)
   ```

   pointing at the output bytes. The output must live in linear memory until the next call; the
   host copies it into `byte[]` or the direct output buffer before returning. A zero length is
   valid (and yields nothing). An empty input skips the allocator and passes `(0, 0)`.
4. Both pointers are treated as unsigned 32-bit offsets and bounds-checked before any access.

`example-wasm/src/lib.rs` contains a complete implementation (`wasmcore_alloc`, `bytes_xor`).

---

## Native runtime (`rust-runtime/`)

- **Engine:** one process-wide `OnceLock<wasmtime::Engine>` shared by all modules, configured
  with `Config::consume_fuel(true)` and `Config::epoch_interruption(true)`. One background
  thread (`wasmcore-epoch`) calls `Engine::increment_epoch()` every 10 ms for the lifetime of
  the process.
- **Handles:** instances live in `OnceLock<RwLock<HashMap<i64, Arc<InstanceSlot>>>>`, where an
  `InstanceSlot` holds the `Mutex<WasmInstance>` and the shared cancellation flag. Compiled
  modules live in a second `OnceLock<RwLock<HashMap<i64, Arc<wasmtime::Module>>>>`. Java only
  ever receives `jlong` handles (starting at 1, never reused). Raw pointers never cross the
  JNI boundary.
- **Lookup vs. execution:** the map lock is held only to clone the slot `Arc`; the instance
  mutex is acquired afterwards. Calls on the same module are serialized; everything else
  (other modules, `load`, `unload`, `cancel`, `compile`) proceeds concurrently.
- **Reload:** the replacement is compiled and instantiated outside every lock (sharing the
  slot's cancellation flag), then the instance mutex is acquired (waiting for in-flight calls
  on this module), and under the map read lock the slot is verified to still be the same and
  swapped. The old instance is dropped after all locks are released. Failed compilation
  leaves the old instance untouched.
- **Resource limits:** every store gets a `StoreLimits` limiter: linear memory capped at the
  module's `memoryLimitBytes`, 100,000 table elements, 8 tables, 4 memories, 2 instances, and
  `trap_on_grow_failure(true)` so a denied `memory.grow` traps with `OUT_OF_MEMORY`. Module
  input larger than `maxModuleBytes` is rejected before compilation.
- **Fuel:** every call refills fuel to the module's budget; exhaustion traps with
  `Trap::OutOfFuel` and is reported as `WasmFuelExhaustedException` naming the configured
  limit.
- **Timeout / cancel:** each store registers an epoch deadline callback that re-arms itself
  one tick at a time. On every tick it checks the shared cancellation flag and the call's
  wall-clock deadline; when either fires it records the reason and returns
  `UpdateDeadline::Interrupt`, which traps the guest. The reason recorded on the store lets
  the error classifier pick `WasmTimeoutException` vs `WasmCancelledException` precisely.
- **Host functions:** registered in `build_linker` via `Linker::func_wrap` per
  `HostFunctionKind` (i32/i64/f64/void/memory-aware) with a closure holding the callback's
  `GlobalRef`; `call_java` attaches the current thread, invokes the matching Java method and
  converts Java exceptions into a `HostFailure` marker error (classified as
  `WasmHostException`). Memory-aware callbacks install a thread-local raw view of the
  caller's linear memory for the duration of the Java call (restored by an RAII guard); the
  `WasmHostContext` JNI methods operate on that view.
- **Generic calls:** `Func::ty` supplies the export's signature; arguments are validated
  against it, result slots are preallocated, and `Func::call` runs with `Val`s. Only
  `i32`/`i64`/`f32`/`f64` are accepted; other value types are rejected with a clear message.
- **Introspection:** export/import metadata (`describe_module`) is collected from the
  compiled `Module` at instantiation (sorted, with kinds and signatures) and copied into
  each instance so `exports()` / `imports()` follow hot reloads.
- **WASI:** `wasi.rs` implements a minimal `wasi_snapshot_preview1` host: args/env from
  `WasiConfig`, capped stdout/stderr capture buffers in `WasiState` (per store), clocks
  (real time via `SystemTime`, monotonic via `Instant`), random bytes (`getrandom`), and
  `proc_exit` via a `ProcExit` error unwound into `WasmExitException`. Filesystem/socket
  calls return `EBADF`/`ENOSYS`. Registered on the linker only when WASI is enabled.
- **Typed failures:** errors carry structured Rust markers (`LoadFailure`, `FuelExhausted`,
  `CallTimeout`, `CallCancelled`, `GuestTrap`, `GuestMemoryLimit`, `HostFailure`, `ProcExit`);
  the JNI boundary constructs the matching Java exception with `new_object`/`throw`, falling
  back to `WasmExecutionException(message)` if a typed class cannot be resolved.
- **Panic safety:** every JNI export runs inside `std::panic::catch_unwind`. Any error or
  panic is converted to a pending Java exception and the export returns a neutral value
  (`0` / `false` / `null` / nothing). Poisoned Rust locks are recovered instead of
  re-panicking.
- **Size-optimized release profile:** `strip = true`, `lto = "thin"`, `codegen-units = 1`
  and trimmed Wasmtime features (see "Native size and performance optimizations").
- **Extension points:** `StoreData` is the per-store host state slot reachable from linker
  closures via `Caller<'_, StoreData>`; extend `wasi.rs` + `register_wasi_preview1` for more
  WASI calls; add a `HostFunctionKind` + linker arm + Java interface for new callback shapes.

### Native library loading (`NativeLoader`)

On the first `WasmCore.loadModule(...)` / `compileModule(...)` call, `NativeLoader.ensureLoaded()`:

1. Normalizes `os.name` → `windows` | `linux` | `macos` (`"darwin"` is checked before `"win"`).
2. Normalizes `os.arch` → `x86_64` (`amd64`, `x86_64`, `x64`) | `aarch64` (`aarch64`, `arm64`).
3. Resolves the exact resource `/natives/<os>-<arch>/<libName>`:

   | Platform | Resource |
   | --- | --- |
   | `windows-x86_64` | `/natives/windows-x86_64/mc_wasm_runtime.dll` |
   | `linux-x86_64` | `/natives/linux-x86_64/libmc_wasm_runtime.so` |
   | `linux-aarch64` | `/natives/linux-aarch64/libmc_wasm_runtime.so` |
   | `macos-x86_64` | `/natives/macos-x86_64/libmc_wasm_runtime.dylib` |
   | `macos-aarch64` | `/natives/macos-aarch64/libmc_wasm_runtime.dylib` |

4. Extracts it to a private temp directory (`deleteOnExit` on the file and directory) and calls
   `System.load(...)`.
5. Caches success in a `volatile` flag guarded by a lock, so concurrent first calls load the
   library exactly once; a failed attempt is not cached.

If the detected OS/architecture is unsupported (for example `windows-aarch64`, `FreeBSD`, or an
unknown CPU), or the JAR has no resource for the detected platform, `ensureLoaded()` throws
`UnsupportedOperationException` whose message names the detected `os.name` and `os.arch` values
and the expected resource path. An OS-level rejection of the extracted library surfaces as
`UnsatisfiedLinkError`.

---

## Multi-loader mod metadata

All three metadata files are templates in `java-lib/src/main/resources/`; `${version}` is expanded
from Gradle's `project.version` by `processResources`, so nothing is hardcoded.

| Loader | File | Key contents |
| --- | --- | --- |
| Fabric, Quilt | `fabric.mod.json` | `schemaVersion: 1`, `id: "wasmcore"`, `version: "${version}"`, `name: "WasmCore"`, `license: "MIT"`, `environment: "*"`, `icon: "assets/wasmcore/icon.png"`, no `entrypoints`, `custom.modmenu.badges: ["library"]`. |
| NeoForge | `META-INF/neoforge.mods.toml` | `modLoader = "lowcodefml"`, `loaderVersion = "[1,)"`, `license = "MIT"`, `[[mods]]` with `modId = "wasmcore"`, `version = "${version}"`, `displayName = "WasmCore"`, `logoFile = "wasmcore.png"`, description. |
| Forge (1.20.x+) | `META-INF/mods.toml` | Same `lowcodefml` setup and the same `[[mods]]` fields, including `logoFile = "wasmcore.png"`. |

`lowcodefml` is FML's built-in language provider for mods without a `@Mod` class, so Forge and
NeoForge load the JAR without any Forge/NeoForge API classes or dependencies. No
`[[dependencies]]` block is declared, which keeps the same JAR usable across Minecraft versions
that run on Java 21. Quilt Loader reads `fabric.mod.json` directly.

Usage from another mod: depend on mod id `wasmcore` (Fabric/Quilt `depends`, NeoForge/Forge
dependency entry, or Jar-in-Jar) and call `WasmCore.loadModule(...)`. The JAR also works as a
plain Java library on the classpath/module path.

---

## Tests

### JUnit 5 (`java-lib/src/test/java`)

71 tests in seven classes:

| Class | Tests | Focus |
| --- | --- | --- |
| `WasmCoreIntegrationTest` | 23 | real `example-wasm` binaries + WAT fixtures: load/call, hot reload, traps, fuel, byte buffers, typed calls, host functions, lifecycle, concurrency |
| `WasmAdvancedFeaturesTest` | 7 | i64/f64/void/memory-aware host callbacks, `WasmHostContext` read/write + misuse, generic `call` (mixed types, multi-value, validation, traps), 0/1-argument long/double calls, `exports()`/`imports()` introspection and binding kinds |
| `WasmCompiledAndMemoryTest` | 9 | `CompiledModule` (independent + concurrent instances, lifecycle), `loadModule(byte[])`, `hotReload(byte[])`, `callVoid`/`callInt` 0–1 args, memory helpers, `maxModuleBytes`, `path()` |
| `WasmSafetyAndTaxonomyTest` | 8 | memory limits, wall-clock timeout, cross-thread cancellation, handle-lease concurrency (other modules not blocked, reload waits for in-flight calls), typed exception taxonomy |
| `WasiIntegrationTest` | 5 | disabled by default; real `wasm32-wasip1` guest (stdout/stderr, args, env, HashMap, clocks, denied filesystem); capture off/capped; `proc_exit` → `WasmExitException` without killing the JVM; option validation |
| `NativeLoaderTest` | 10 | OS/arch normalization, exact resource paths for all five platforms, unsupported platform / missing resource errors, loading the bundled native |
| `WasmModuleOptionsTest` | 9 | pure-Java option defaults, immutability, validation of fuel/memory/timeout/size limits and host bindings |

Highlights:

1. **Load + call** – native library loads; `add(10, 32) == 42`; unique handles; independent modules; per-call fuel refill over thousands of calls.
2. **Hot reload** – `hotReload()` swaps a `v1` file for a `v2` binary while the `WasmModule` object and handle stay the same; failed reload keeps the old instance; swapping in a valid module with different exports (and `hasExport` reflecting it) works; `hotReload(byte[])` works for in-memory modules and keeps options + host bindings.
3. **Traps** – `trap_div(42, 0)` (Rust's checked `/` panics, which with `panic = "abort"` becomes a wasm `unreachable` trap), `trap_unreachable`, and a raw `i32.div_s` WAT fixture ("integer divide by zero") all throw typed `WasmTrapException`s; the module still works afterwards.
4. **Fuel limit** – `spin_forever` is terminated by Wasmtime fuel; a module with `withFuelLimit(5_000)` exhausts on a 100k-iteration loop with `WasmFuelExhaustedException` naming the 5000-unit limit while short loops still work; the default budget completes the 100k-iteration loop.
5. **Memory limits** – `memory.grow` beyond a 64 KiB budget traps with `TrapKind.OUT_OF_MEMORY`, memory stays at one page, the module remains usable, and the default limit allows growth; a module whose initial memory exceeds the limit fails to load with `WasmLoadException`.
6. **Wall-clock timeout / cancellation** – with a huge fuel budget and `withTimeout(150 ms)`, an infinite loop fails with `WasmTimeoutException` (`timeoutMillis() == 150`); another thread calling `cancel()` makes a running loop fail with `WasmCancelledException` within milliseconds; both leave the module usable.
7. **Handle lease** – while one module is blocked inside a host function, loading/using/unloading another module completes promptly; `hotReload` waits for the in-flight call on its own module, the in-flight call finishes on the old instance and subsequent calls use the new one with host bindings intact.
8. **Byte buffers** – 64 KiB round trip through `callBytes(String, byte[])` and through direct `ByteBuffer`s (position/limit offsets honoured, read-only direct input, zero-capacity buffers, overlapping input/output in the same buffer, too-small output error leaving the output position unchanged, heap/read-only-output rejection).
9. **Host functions** – all five callback kinds (i32, i64, f64, void, memory-aware with `WasmHostContext` reading/writing guest memory), context misuse outside the callback, missing memory export error, Java exceptions surfacing as `WasmHostException` without corrupting the module, missing-import errors, a host function calling another module, and re-entrant self-calls being rejected without deadlock.
10. **Compiled modules** – compile once, instantiate independent instances (separate globals and memory), call four instances concurrently from a thread pool, release compiled handle while instances keep working, `newInstance()` after `close()` throws `IllegalStateException`.
11. **Memory helpers** – `memorySizeBytes`, `writeMemory`/`readMemory` round trips, guest `read_byte` seeing host writes at `allocate()`d pointers, out-of-bounds and invalid-argument errors, clear error when the module exports no `memory` or no `wasmcore_alloc`.
12. **Generic calls & introspection** – `call(...)` with mixed i32/i64/f32/f64 arguments, multi-value results, zero-arg void calls, wrong arity/type errors, unsupported Java argument types, trap classification; `exports()`/`imports()` contents, sorting and hot-reload updates.
13. **Concurrency** – 400 calls from 8 threads across two modules.

### Rust unit tests (`rust-runtime/src/lib.rs`)

`cargo test --manifest-path rust-runtime/Cargo.toml` runs 27 tests using inline WAT modules with
no JVM required: load/unload/handles, reload + failed reload, missing exports/signatures, trap
classification, default and custom fuel limits, wall-clock timeout, cross-thread cancellation,
memory limits on growth (classified as `GuestMemoryLimit`) and at instantiation, typed calls
(`i64`/`f64`), 0/1-argument and void calls, `hasExport`, memory helpers (`readMemory`/
`writeMemory`/`memorySize`/`allocate`), `callBytes`/`callBytesInto`, compile-once/instantiate-
many and compiled-handle lifecycle, `maxModuleBytes`, rejection of imports without host
functions, host-function registration and `HostFailure` marker survival through Wasmtime's
error wrapping, generic `call` (mixed types, multi-value results, validation, traps), export/
import metadata descriptions, and argument parsing. Java host callbacks and WASI are exercised
end to end by the JUnit integration tests, which have a real JVM.

### Example fixtures

- `example-wasm/` (`wasm32-unknown-unknown`): `v1` — `add(a, b) = a + b`, `bytes_xor` key `0xAA`;
  `v2` (`--features v2`) — `add(a, b) = a + b + 1`, `bytes_xor` key `0x55`. Both export `add`,
  `mul_i64`, `mid_f64`, `count_loop`, `trap_div`, `trap_unreachable`, `spin_forever`,
  `wasmcore_alloc`, `bytes_xor` and `memory` (and no imports).
- `example-wasi/` (`wasm32-wasip1` binary): reads args/env, uses a `HashMap`, prints to
  stdout/stderr, checks realtime/monotonic clocks, confirms filesystem access is denied and
  exits with a configurable `proc_exit` code.

---

## CI (`.github/workflows/build.yml`)

Triggers: pushes and pull requests to `main`, and tags matching `v*`.

0. **`rust-tests`** — `ubuntu-latest`: runs `cargo test --locked --manifest-path
   rust-runtime/Cargo.toml` (the 27 Rust unit tests) with `Swatinem/rust-cache@v2`.
1. **`build-natives`** — matrix over five runners/targets, with Rust build caching
   (`Swatinem/rust-cache@v2`):

   | Platform | Runner | Rust target | Artifact |
   | --- | --- | --- | --- |
   | `windows-x86_64` | `windows-latest` | `x86_64-pc-windows-msvc` | `native-windows-x86_64` (`mc_wasm_runtime.dll`) |
   | `linux-x86_64` | `ubuntu-latest` | `x86_64-unknown-linux-gnu` | `native-linux-x86_64` (`libmc_wasm_runtime.so`) |
   | `linux-aarch64` | `ubuntu-24.04-arm` | `aarch64-unknown-linux-gnu` | `native-linux-aarch64` (`libmc_wasm_runtime.so`) |
   | `macos-aarch64` | `macos-14` | `aarch64-apple-darwin` | `native-macos-aarch64` (`libmc_wasm_runtime.dylib`) |
   | `macos-x86_64` | `macos-14` | `x86_64-apple-darwin` | `native-macos-x86_64` (`libmc_wasm_runtime.dylib`) |

   Each job installs the target with `rustup target add`, caches the Cargo build,
   runs `cargo build --release --locked --target <target>` in `rust-runtime/`, and uploads the
   single library as `native-<platform>`.

2. **`package-jar`** (`needs: build-natives`, `ubuntu-latest`):
   - checks out the repo, sets up JDK 21 and a Rust toolchain with `wasm32-unknown-unknown`
     and `wasm32-wasip1` (for the example fixtures);
   - downloads the five `native-*` artifacts into `java-lib/src/main/resources/natives/<platform>/`;
   - builds the universal JAR with `./gradlew jar -PskipCargoBuild=true`;
   - verifies the JAR (shell step): `jar tf` asserts all five native libraries, the three
     metadata files, `MANIFEST.MF` and both mod icons (`assets/wasmcore/icon.png`,
     `wasmcore.png`) are present, checks there is no unexpanded `${version}`, checks
     `Automatic-Module-Name: dev.wasmcore`, then runs
     `./gradlew verifyJar -PskipCargoBuild=true -PrequireAllNatives=true` for JSON/TOML/manifest/icon
     validation;
   - runs `./gradlew test -PskipCargoBuild=true` on Linux x86_64 to confirm the packaged
     `linux-x86_64` native loads and all 71 JUnit tests pass;
   - uploads the final `wasmcore-<version>.jar` as the `wasmcore-jar` workflow artifact.

3. **`release`** (`needs: package-jar`, only on `v*` tags): downloads `wasmcore-jar` and creates
   (or updates) the GitHub Release for the tag with the universal JAR attached, using the
   preinstalled `gh` CLI and the workflow's `GITHUB_TOKEN`.

---

## Scope and possible next steps

**Implemented:** singleton fuel- and epoch-enabled Wasmtime engine; handle-lease instance table
plus compiled-module table; `load` / `reload` / `unload` / `cancel` / `compile`; file-backed and
in-memory loading; compile-once → many instances; `callVoid`, `callInt`/`callLong`/`callDouble`
(0/1/2 args), generic `call` (mixed types + multi-value results), `callBytes` (`byte[]` and
direct `ByteBuffer`), `hasExport`, `exports()`/`imports()` introspection, `readMemory` /
`writeMemory` / `memorySizeBytes` / `allocate`; per-module fuel budgets, wall-clock timeouts,
linear-memory/table limits, maximum module size and host-function bindings
(`WasmModuleOptions`); five host-callback kinds including memory-aware callbacks
(`WasmHostContext`); opt-in minimal WASI Preview 1 (args, env, captured stdio, clocks, random,
`proc_exit`, no filesystem); typed exception hierarchy with `TrapKind` (including `EXIT`);
panic-safe JNI error mapping; cross-platform native extraction/loading; universal multi-loader
metadata, icons and manifest; trimmed Wasmtime feature set, size-optimized release profile and
reproducible JAR; Gradle + Cargo automation (dev, fast-dev and CI packaging modes) with JAR
verification; GitHub Actions CI with Rust cache, Rust unit tests and tag releases; 27 Rust unit
tests and 71 JUnit tests.

**Ideas that remain open:**

1. **More WASI capabilities** – the built-in Preview 1 host deliberately denies filesystem and
   network access. Optional read-only preopened directories (or an in-memory virtual
   filesystem), `poll_oneoff`, `sock_*`, and richer `fd_fdstat_get` would extend it without
   changing the sandboxed default. WASI Preview 2 / components remain out of scope because
   they require Wasmtime's `component-model` + `async` features.
2. **More host-function shapes** – memory-aware variants for `i64`/`f64`/void callbacks, and
   zero/one-argument host callbacks, would follow the same `HostFunctionKind` pattern.
3. **More call shapes** – 1-argument void and 3+ argument typed fast paths (the generic `call`
   already covers them), plus instance pooling per handle if parallel calls on one module
   become important.
4. **Loader smoke tests in CI** – boot real Fabric/Quilt/NeoForge/Forge dev instances with the
   universal JAR in `mods/` to validate the metadata against the real loaders.
5. **Developer ergonomics** – a Javadoc JAR and a short guide for mod authors (running heavy
   calls off the server tick thread, server-thread safety, Jar-in-Jar/dependency snippets for
   each loader).
