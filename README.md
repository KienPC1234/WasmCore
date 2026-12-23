# WasmCore

A standalone, pure-Java **library mod** that lets other Minecraft mods load, run and hot-reload WebAssembly (`.wasm`) modules safely, without any mod having to ship native libraries or write JNI.

- **Mod id:** `wasmcore` — one universal JAR for **Fabric, Quilt, NeoForge and Forge** (all Minecraft versions supporting Java 21+).
- **Java API:** `dev.wasmcore.WasmCore`, `WasmModule`, `WasmModuleOptions`, `WasmHostFunction`, `HostFunctionBinding`, `WasmExecutionException` — **no Minecraft, Fabric, Quilt, NeoForge or Forge compile dependencies**.
- **Native runtime:** a small Rust `cdylib` (`mc_wasm_runtime`) embedding [Wasmtime](https://wasmtime.dev), loaded through JNI with opaque handles.
- **Cross-platform:** the release JAR bundles native runtimes for `windows-x86_64`, `linux-x86_64`, `linux-aarch64`, `macos-x86_64` and `macos-aarch64`.
- **Sandboxed execution:** per-module fuel budgets bound runaway guest code; traps, fuel exhaustion and host-function failures become catchable `WasmExecutionException`s and never crash the JVM.
- **Host functions:** guest imports can call back into Java (`WasmHostFunction`, `(i32, i32) -> i32`).
- **Bulk data:** `callBytes` copies through `byte[]`; the direct-`ByteBuffer` overload reads/writes JNI direct buffers without intermediate array copies.
- **Hot reload:** atomically swap the guest binary behind the same handle, re-applying the module's options and host bindings.

---

## Repository layout

| Path | What it is |
| --- | --- |
| `rust-runtime/` | Rust `cdylib` (crate `wasmcore-runtime`, library `mc_wasm_runtime`) wrapping Wasmtime and exporting JNI functions. |
| `java-lib/` | Pure Java 21 Gradle project (`:java-lib`). Public API, JNI loader, mod metadata for all four loaders, tests; packages classes + metadata + natives into one JAR. |
| `example-wasm/` | Minimal Rust crate targeting `wasm32-unknown-unknown`, built in two variants (`v1`, `v2`) as fixtures for the integration tests. |
| `assets/icon/` | Mod icon sources: `WasmCore.png` (256×256, packaged into the JAR) plus `WasmCore.svg` and `WasmCore-transparent.svg`. |
| `.github/workflows/build.yml` | CI: builds the native runtime on 5 platforms, assembles and verifies the universal JAR, runs the JUnit suite, publishes GitHub Releases for `v*` tags. |
| `gradlew`, `gradlew.bat`, `gradle/` | Gradle 8.11.1 wrapper. |

---

## Requirements

- **JDK 21** (Gradle toolchain `21`).
- **Rust stable** with the `wasm32-unknown-unknown` target for the example module and tests:
  ```bash
  rustup target add wasm32-unknown-unknown
  ```
- `cargo` and a JDK 21 (`JAVA_HOME`) available to Gradle.

---

## Build, test, package

### Local dev mode (default)

```bash
./gradlew build      # cargo build --release (host) -> copy native -> test -> verifyJar -> jar
./gradlew test       # builds native runtime + example-wasm, runs JUnit 5
./gradlew jar        # java-lib/build/libs/wasmcore-1.0.0.jar (host native included)
```

What happens in dev mode:

1. `cargoBuildNative` runs `cargo build --release` in `rust-runtime/` for the current host.
   The release profile uses `strip = true`, `lto = "thin"`, `codegen-units = 1` to keep the
   bundled library small without giving up Wasmtime runtime performance.
2. `copyNativeLibrary` copies the output (`mc_wasm_runtime.dll`, `libmc_wasm_runtime.so` or
   `libmc_wasm_runtime.dylib`) into `java-lib/src/main/resources/natives/<os>-<arch>/`.
3. `processResources` (which `jar`, `classes` and `test` all depend on) expands `${version}`
   in the loader metadata files and packages the natives.
4. `buildExampleWasm` / `buildExampleWasmV2` build the two `example-wasm` variants; their
   paths are passed to JUnit via `-Dwasmcore.test.wasm.v1` / `-Dwasmcore.test.wasm.v2`.

> The first release build compiles Wasmtime + Cranelift and takes several minutes; later
> builds are incremental. `cargo test --manifest-path rust-runtime/Cargo.toml` runs the
> Rust-only unit tests (debug, fast, no JVM).

### CI packaging mode (`-PskipCargoBuild=true`)

```bash
# Put pre-built libraries under java-lib/src/main/resources/natives/<os>-<arch>/ first.
./gradlew jar -PskipCargoBuild=true          # no cargo task is registered for the native runtime
./gradlew verifyJar -PskipCargoBuild=true -PrequireAllNatives=true
./gradlew test -PskipCargoBuild=true         # still builds example-wasm (needed by the JUnit tests)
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

In local dev mode the JAR only contains the native library for the host platform. The CI
`package-jar` job downloads all five native artifacts and builds the complete universal JAR.

---

## Quick start (Java API)

```java
import dev.wasmcore.HostFunctionBinding;
import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmExecutionException;
import dev.wasmcore.WasmModule;
import dev.wasmcore.WasmModuleOptions;

import java.nio.ByteBuffer;
import java.nio.file.Path;

// Per-module fuel budget + Java host functions the guest may import.
WasmModuleOptions options = WasmModuleOptions.defaults()
        .withFuelLimit(2_000_000)
        .withHostFunction("env", "host_add", (a, b) -> a + b);

try (WasmModule module = WasmCore.loadModule(Path.of("example.wasm"))) {
    int sum = module.callInt("add", 10, 32);              // 42
    long product = module.callLong("mul_i64", 6L, 7L);    // 42
    double midpoint = module.callDouble("mid_f64", 2.0, 5.0); // 3.5
    boolean hasAdd = module.hasExport("add");             // true

    byte[] out = module.callBytes("bytes_xor", input);    // bulk data via byte[]
    int written = module.callBytes("bytes_xor", directIn, directOut); // direct ByteBuffer

    module.hotReload();                                   // same handle, new binary

    try {
        module.callInt("spin_forever", 0, 0);
    } catch (WasmExecutionException e) {
        // "WebAssembly fuel exhausted ... execution exceeded the per-call fuel limit of 2000000 units"
    }
    // The module is still usable here.
}

// Host functions: guest imports env.host_add / env.host_mul and calls them.
try (WasmModule hostModule = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
    int result = hostModule.callInt("call_host_add", 20, 22); // host_add(20, 22) -> 42
}
```

### Public API

| Type / method | Purpose |
| --- | --- |
| `WasmCore.loadModule(Path)` | Reads the file, compiles and instantiates it with default options, returns an owned `WasmModule`. |
| `WasmCore.loadModule(Path, WasmModuleOptions)` | Same, with a per-call fuel budget and host-function bindings. |
| `WasmModule.callInt(String, int, int)` | Calls an exported `(i32, i32) -> i32` function. |
| `WasmModule.callLong(String, long, long)` | Calls an exported `(i64, i64) -> i64` function. |
| `WasmModule.callDouble(String, double, double)` | Calls an exported `(f64, f64) -> f64` function. |
| `WasmModule.callBytes(String, byte[])` | Calls a byte-buffer export `(i32, i32) -> i64`, returning the output as a new `byte[]`. |
| `WasmModule.callBytes(String, ByteBuffer, ByteBuffer)` | Same guest ABI using direct `ByteBuffer`s (no intermediate arrays); returns bytes written and advances the output position. |
| `WasmModule.hasExport(String)` | Whether the current instance exports a function/memory with this name. |
| `WasmModule.hotReload()` | Re-reads the module file and atomically swaps the instance behind the same handle, re-applying options and host bindings. Returns `false` if the handle is no longer loaded; throws `WasmExecutionException` (leaving the old instance running) if the new bytes are invalid. |
| `WasmModule.close()` | Unloads the native instance and releases host-callback references. Idempotent. |
| `WasmModule.options()`, `isClosed()`, `handle()`, `path()` | Introspection. |
| `WasmModuleOptions` | Immutable module options: `defaults()`, `DEFAULT_FUEL_LIMIT` (10,000,000), `withFuelLimit(long)`, `withHostFunction(...)`, `fuelLimit()`, `hostFunctions()`. Re-applied on `hotReload()`. |
| `WasmHostFunction` | `@FunctionalInterface int invoke(int a, int b)` — Java callback for a guest import. |
| `HostFunctionBinding` | `record (String module, String name, WasmHostFunction function)` with `of(...)`. |
| `WasmExecutionException` | Unchecked exception for every runtime failure: invalid WASM, missing import, missing export/signature mismatch, traps, fuel exhaustion, host-function failures, I/O while reading, caught native panics. |

After `close()`, every other method throws `IllegalStateException`. Using anything other than
the public types above is unsupported (`dev.wasmcore.internal.*` is internal).

### Host functions (Java callbacks)

A guest may import functions with signature `(i32, i32) -> i32`. Bind them with
`WasmModuleOptions.withHostFunction(module, name, callback)` (or pass a `HostFunctionBinding`):

```java
WasmModuleOptions options = WasmModuleOptions.defaults()
        .withHostFunction("env", "host_add", (a, b) -> a + b)
        .withHostFunction(HostFunctionBinding.of("env", "host_mul", (a, b) -> a * b));
try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
    int r = module.callInt("call_host_add", 20, 22); // guest's env.host_add(20, 22) -> 42
}
```

```wat
(module
  (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
  (func (export "call_host_add") (param i32 i32) (result i32)
    local.get 0 local.get 1 call $host_add))
```

How it behaves:

- On the native side each binding is registered on the Wasmtime `Linker` with
  `Linker::func_wrap`; the closure owns a JNI global reference to the callback. Invocations
  attach the current thread to the JVM (already attached, so cheap), call
  `invoke(int, int)`, and return the `int` result to the guest.
- **Exceptions**: if the callback throws, its `toString()` is captured, the pending Java
  exception is cleared, the guest call traps, and the outer Java call throws
  `WasmExecutionException` whose message contains the exception text (for example
  ``host function `env.host_add` threw java.lang.IllegalStateException: boom``). The module
  stays usable.
- **Missing imports**: a module import without a matching binding fails to instantiate with
  a `WasmExecutionException` naming the unknown import. Imports are not exports, so
  `hasExport("host_add")` is `false` for an import.
- **Hot reload**: `hotReload()` re-applies the same `WasmModuleOptions` (fuel limit and host
  bindings) when instantiating the replacement binary.
- **Re-entrancy**: calling back into the *same* `WasmModule` from inside its own host
  function is rejected with `IllegalStateException` (surfacing as `WasmExecutionException`
  from the outer call) instead of deadlocking on the native instance lock. Calling a
  *different* module (or the same module from another thread) works normally.
- **Concurrency**: one `WasmHostFunction` instance may be invoked from multiple threads if
  different modules use it; calls on the same module are serialized.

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

### Typed calls and introspection

| Method | Guest signature | Notes |
| --- | --- | --- |
| `callInt(name, int, int)` | `(i32, i32) -> i32` | |
| `callLong(name, long, long)` | `(i64, i64) -> i64` | |
| `callDouble(name, double, double)` | `(f64, f64) -> f64` | |
| `callBytes(name, byte[])` / `callBytes(name, ByteBuffer, ByteBuffer)` | `(i32, i32) -> i64` | byte-buffer ABI |
| `hasExport(name)` | — | true for exported functions and memory (`"memory"`); reflects hot reloads |

A missing export or a mismatched signature throws `WasmExecutionException` naming the export
and the expected signature.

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
  with `Config::consume_fuel(true)`.
- **Handles:** modules are stored in `OnceLock<RwLock<HashMap<i64, Mutex<WasmInstance>>>>`. Java
  only ever receives `jlong` handles (starting at 1, never reused). Raw pointers never cross the
  JNI boundary.
- **Locking:** the map's `RwLock` guards slot lifetime; each slot's `Mutex` guards the Wasmtime
  `Store`. Calls on different modules run concurrently; calls on the same module are serialized.
  `reload` compiles the replacement *outside* all locks so the old instance keeps serving calls
  during compilation, then takes the write lock and swaps the instance in place; the old instance
  is dropped after the locks are released. A failed compile leaves the old instance untouched.
- **Fuel:** every call (`callInt`/`callLong`/`callDouble`, and `callBytes*` before its allocator
  and target calls) resets the store's fuel to the module's configured budget (from
  `WasmModuleOptions`, default 10,000,000 units). Exhaustion traps with `Trap::OutOfFuel` and is
  reported as `WasmExecutionException` naming the configured limit; the store remains usable and
  the next call gets a full budget again.
- **Host functions:** registered in `build_linker` via `Linker::func_wrap` with a closure that
  holds the callback's `GlobalRef`; `invoke_java_host` attaches the current thread, calls
  `invoke(int, int)` and converts Java exceptions into wasm traps. The `JavaVM` handle is captured
  once in a `OnceLock` on the first `load`/`reload`.
- **Panic safety:** every JNI export runs inside `std::panic::catch_unwind`. Any error or panic is
  converted to a pending `dev.wasmcore.WasmExecutionException` via `env.throw_new(...)` and the
  export returns a neutral value (`0` / `false` / `null` / nothing). Poisoned Rust locks are
  recovered instead of re-panicking.
- **Size-optimized release profile:** `strip = true`, `lto = "thin"`, `codegen-units = 1` in
  `rust-runtime/Cargo.toml`. JNI exports remain in the dynamic symbol table.
- **Extension points:** `StoreData` is the per-store host state slot reachable from linker
  closures via `Caller<'_, StoreData>`; WASI or additional native host APIs would be registered
  in `build_linker`; other host-function signatures would add a second registration path and
  matching Java functional interface.

### Native library loading (`NativeLoader`)

On the first `WasmCore.loadModule(...)` call, `NativeLoader.ensureLoaded()`:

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

`WasmCoreIntegrationTest` (23 tests) runs against real `example-wasm` binaries built for
`wasm32-unknown-unknown` plus inline WAT fixtures; `NativeLoaderTest` (10 tests) and
`WasmModuleOptionsTest` (6 pure-Java tests) cover the loader and options logic.

`WasmCoreIntegrationTest`:

1. **Load + call** – native library loads; `add(10, 32) == 42`; unique handles; independent modules; per-call fuel refill over thousands of calls.
2. **Hot reload** – `hotReload()` swaps a `v1` file for a `v2` binary (`add(10, 32)` 42 → 43, `bytes_xor` key changes) while the `WasmModule` object and handle stay the same; failed reload keeps the old instance; swapping in a valid module with different exports (and `hasExport` reflecting it) works; reload can be repeated.
3. **Traps** – `trap_div(42, 0)` (Rust's checked `/` panics, which with `panic = "abort"` becomes a wasm `unreachable` trap), `trap_unreachable`, and a raw `i32.div_s` WAT fixture ("integer divide by zero") all throw `WasmExecutionException`; the module still works afterwards.
4. **Fuel limit** – `spin_forever` is terminated by Wasmtime fuel; a module loaded with `withFuelLimit(5_000)` exhausts on a 100k-iteration loop with an error naming the 5000-unit limit while short loops still work; the default budget completes the 100k-iteration loop.
5. **Byte buffers** – 64 KiB round trip through `callBytes(String, byte[])` and through direct `ByteBuffer`s (position/limit offsets honoured, read-only direct input, zero-capacity buffers, overlapping input/output in the same buffer, too-small output error leaving the output position unchanged, heap/read-only-output rejection).
6. **Typed calls and introspection** – `callLong("mul_i64", ...)`, `callDouble("mid_f64", ...)`, wrong-signature errors, `hasExport` for functions and `"memory"` and across hot reloads.
7. **Host functions** – guest→Java calls with captured arguments, hot reload re-applying bindings, Java exceptions surfacing as `WasmExecutionException` without corrupting the module, missing-import errors, a host function calling another module, and re-entrant self-calls being rejected without deadlock.
8. **Lifecycle and errors** – idempotent `close()`, use-after-close, invalid/truncated/missing files, missing exports, wrong signatures.
9. **Concurrency** – 400 calls from 8 threads across two modules.

`NativeLoaderTest` covers OS/architecture normalization (`amd64`/`x86_64` → `x86_64`,
`aarch64`/`arm64` → `aarch64`, macOS vs Windows ordering), exact resource-path resolution for all
five platforms, `UnsupportedOperationException` for unsupported combinations and for a missing
bundled resource (message names the detected OS, architecture and expected `/natives/...` path),
and loading the bundled native runtime.

`WasmModuleOptionsTest` covers defaults, immutability, validation of fuel limits/bindings and
null-argument checks that run before any native call.

### Rust unit tests (`rust-runtime/src/lib.rs`)

`cargo test --manifest-path rust-runtime/Cargo.toml` runs 17 tests using inline WAT modules with
no JVM required: load/unload/handles, reload + failed reload, missing exports/signatures, traps,
default and custom fuel limits, typed calls (`i64`/`f64`), `hasExport`, `callBytes` and
`callBytesInto` (including too-small output buffers), rejection of imports without host
functions, buffer-region/fuel parsing validation, and panic payload formatting. Host-function
callbacks are exercised end to end by the JUnit integration tests, which have a real JVM.

### Example wasm (`example-wasm/`)

- `v1` (default features): `add(a, b) = a + b`, `bytes_xor` key `0xAA`.
- `v2` (`--features v2`): `add(a, b) = a + b + 1`, `bytes_xor` key `0x55`.
- Both export `add`, `mul_i64`, `mid_f64`, `count_loop`, `trap_div`, `trap_unreachable`,
  `spin_forever`, `wasmcore_alloc`, `bytes_xor` and `memory` (and no imports).

---

## CI (`.github/workflows/build.yml`)

Triggers: pushes and pull requests to `main`, and tags matching `v*`.

1. **`build-natives`** — matrix over five runners/targets:

   | Platform | Runner | Rust target | Artifact |
   | --- | --- | --- | --- |
   | `windows-x86_64` | `windows-latest` | `x86_64-pc-windows-msvc` | `native-windows-x86_64` (`mc_wasm_runtime.dll`) |
   | `linux-x86_64` | `ubuntu-latest` | `x86_64-unknown-linux-gnu` | `native-linux-x86_64` (`libmc_wasm_runtime.so`) |
   | `linux-aarch64` | `ubuntu-24.04-arm` | `aarch64-unknown-linux-gnu` | `native-linux-aarch64` (`libmc_wasm_runtime.so`) |
   | `macos-aarch64` | `macos-14` | `aarch64-apple-darwin` | `native-macos-aarch64` (`libmc_wasm_runtime.dylib`) |
   | `macos-x86_64` | `macos-14` | `x86_64-apple-darwin` | `native-macos-x86_64` (`libmc_wasm_runtime.dylib`) |

   Each job installs the target with `rustup target add`, runs
   `cargo build --release --locked --target <target>` in `rust-runtime/`, and uploads the single
   library as `native-<platform>`.

2. **`package-jar`** (`needs: build-natives`, `ubuntu-latest`):
   - checks out the repo, sets up JDK 21 and a Rust toolchain with `wasm32-unknown-unknown`
     (for the `example-wasm` test fixtures);
   - downloads the five `native-*` artifacts into `java-lib/src/main/resources/natives/<platform>/`;
   - builds the universal JAR with `./gradlew jar -PskipCargoBuild=true`;
   - verifies the JAR (shell step): `jar tf` asserts all five native libraries, the three
     metadata files, `MANIFEST.MF` and both mod icons (`assets/wasmcore/icon.png`,
     `wasmcore.png`) are present, checks there is no unexpanded `${version}`, checks
     `Automatic-Module-Name: dev.wasmcore`, then runs
     `./gradlew verifyJar -PskipCargoBuild=true -PrequireAllNatives=true` for JSON/TOML/manifest/icon
     validation;
   - runs `./gradlew test -PskipCargoBuild=true` on Linux x86_64 to confirm the packaged
     `linux-x86_64` native loads and all JUnit tests pass;
   - uploads the final `wasmcore-<version>.jar` as the `wasmcore-jar` workflow artifact.

3. **`release`** (`needs: package-jar`, only on `v*` tags): downloads `wasmcore-jar` and creates
   (or updates) the GitHub Release for the tag with the universal JAR attached, using the
   preinstalled `gh` CLI and the workflow's `GITHUB_TOKEN`.

---

## Scope and possible next steps

**Implemented:** singleton fuel-enabled Wasmtime engine; thread-safe handle table; `load` /
`reload` / `unload`; `callInt`, `callLong`, `callDouble`, `callBytes` (`byte[]` and direct
`ByteBuffer`), `hasExport`; per-module fuel budgets and host-function bindings
(`WasmModuleOptions`); Java host callbacks with exception trapping and re-entrancy protection;
panic-safe JNI error mapping; cross-platform native extraction/loading; universal multi-loader
metadata and manifest; Gradle + Cargo automation (dev and CI packaging modes) with JAR
verification; GitHub Actions matrix CI and tag releases; Rust unit tests and JUnit 5
integration tests.

**Ideas that remain open (no API changes required to add them):**

1. **More host-function signatures** – currently `(i32, i32) -> i32`; `i64`/`f64`/void or
   multi-argument callbacks would add linker registrations and matching Java functional
   interfaces.
2. **WASI** – an opt-in WASI preview1 linker in `build_linker` (plus Java-side policy for
   filesystem/env/clock access) would let standard Rust/C WASI guests run on top of the same
   handle, fuel and reload machinery.
3. **Epoch-based wall-clock timeouts** – fuel bounds executed instructions; a `Config::
   epoch_interruption(true)` ticker thread would add wall-clock deadlines or cancellation.
4. **Handle-lease refactor** – storing `Arc<Mutex<WasmInstance>>` in the map would let calls
   release the map lock before executing so a long call on one module never delays `load` or
   `unload` of another. The current layout matches the original design and calls are bounded by
   fuel, so the window is small.
5. **Loader smoke tests in CI** – boot real Fabric/Quilt/NeoForge/Forge dev instances with the
   universal JAR in `mods/` to validate the metadata against the real loaders.
6. **More call shapes** – zero-argument / single-argument exports, multi-value results, or
   instance pooling per handle for parallel calls on the same module.
