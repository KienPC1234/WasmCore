# WasmCore

A standalone, pure-Java **library mod** that lets other Minecraft mods load, run and hot-reload WebAssembly (`.wasm`) modules safely, without any mod having to ship native libraries or write JNI.

- **Mod id:** `wasmcore` — one universal JAR for **Fabric, Quilt, NeoForge and Forge** (all Minecraft versions supporting Java 21+).
- **Java API:** `dev.wasmcore.WasmCore`, `WasmModule`, `WasmExecutionException` — **no Minecraft, Fabric, Quilt, NeoForge or Forge compile dependencies**.
- **Native runtime:** a small Rust `cdylib` (`mc_wasm_runtime`) embedding [Wasmtime](https://wasmtime.dev), loaded through JNI with opaque handles.
- **Cross-platform:** the release JAR bundles native runtimes for `windows-x86_64`, `linux-x86_64`, `linux-aarch64`, `macos-x86_64` and `macos-aarch64`.

---

## Repository layout

| Path | What it is |
| --- | --- |
| `rust-runtime/` | Rust `cdylib` (crate `wasmcore-runtime`, library `mc_wasm_runtime`) wrapping Wasmtime and exporting JNI functions. |
| `java-lib/` | Pure Java 21 Gradle project (`:java-lib`). Public API, JNI loader, mod metadata for all four loaders, tests; packages classes + metadata + natives into one JAR. |
| `example-wasm/` | Minimal Rust crate targeting `wasm32-unknown-unknown`, built in two variants (`v1`, `v2`) as fixtures for the integration tests. |
| `.github/workflows/build.yml` | CI: builds the native runtime on 5 platforms, assembles and verifies the universal JAR, runs the JUnit suite. |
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
   `environment: "*"`, `custom.modmenu.badges` containing `library`, no `entrypoints`).
3. Both TOML files are parsed with a real TOML parser (`org.tomlj:tomlj`, a build-script
   dependency of `java-lib`) with zero parse errors, and contain `modLoader = "lowcodefml"`,
   `loaderVersion = "[1,)"`, `license = "MIT"`, exactly one `[[mods]]` entry with
   `modId = "wasmcore"`, the resolved `version`, `displayName = "WasmCore"` and a description.
4. `META-INF/MANIFEST.MF` contains `Automatic-Module-Name: dev.wasmcore`,
   `Implementation-Title: WasmCore`, `Implementation-Version: <version>` and `FMLModType: MOD`.
5. The JAR contains the native library for the build host (or all five with
   `-PrequireAllNatives=true`).

---

## Universal JAR contents

`java-lib/build/libs/wasmcore-1.0.0.jar`:

```
dev/wasmcore/...                              public API + internal loader/bindings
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
import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmExecutionException;
import dev.wasmcore.WasmModule;

import java.nio.file.Path;

try (WasmModule module = WasmCore.loadModule(Path.of("example.wasm"))) {
    int sum = module.callInt("add", 10, 32);              // 42
    byte[] out = module.callBytes("bytes_xor", input);    // bulk data, see ABI below

    // Re-read the same file and atomically swap the guest instance:
    module.hotReload();

    // Guest traps / fuel exhaustion are catchable:
    try {
        module.callInt("spin_forever", 0, 0);
    } catch (WasmExecutionException e) {
        // "WebAssembly fuel exhausted ..."
    }
    // The module is still usable here.
}
```

### Public API

| Type | Purpose |
| --- | --- |
| `dev.wasmcore.WasmCore.loadModule(Path)` | Reads the file, compiles and instantiates it, returns an owned `WasmModule`. |
| `WasmModule.callInt(String, int, int)` | Calls an exported `(i32, i32) -> i32` function. |
| `WasmModule.callBytes(String, byte[])` | Calls an exported byte-buffer function `(i32, i32) -> i64`. |
| `WasmModule.hotReload()` | Re-reads the module file and atomically swaps the instance behind the same handle. Returns `false` if the handle is no longer loaded; throws `WasmExecutionException` (leaving the old instance running) if the new bytes are invalid. |
| `WasmModule.close()` | Unloads the native instance. Idempotent. |
| `WasmModule.isClosed()`, `handle()`, `path()` | Introspection. |
| `WasmExecutionException` | Unchecked exception for every runtime failure: invalid WASM, missing export/signature mismatch, traps, fuel exhaustion, I/O while reading, caught native panics. |

After `close()`, every other method throws `IllegalStateException`. Using anything other than
`WasmCore` / `WasmModule` / `WasmExecutionException` is unsupported (`dev.wasmcore.internal.*`
is internal).

### Byte-buffer ABI (`callBytes`)

Used for bulk data without host functions:

1. The module exports linear memory as `memory`.
2. For non-empty input the module exports `wasmcore_alloc(len: i32) -> i32` returning a pointer
   to `len` writable bytes. The host copies the input there (bounds-checked against linear memory).
3. The called export has signature `(ptr: i32, len: i32) -> i64`. It returns a packed descriptor

   ```
   (ptr as u32 as u64) << 32 | (len as u32 as u64)
   ```

   pointing at the output bytes. The output must live in linear memory until the next call; the
   host copies it into a fresh Java `byte[]` before returning. A zero length is valid (and yields
   an empty array). An empty input skips the allocator and passes `(0, 0)`.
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
- **Fuel:** every call (`callInt`, and `callBytes` before its target call) resets the store's fuel
  to `DEFAULT_FUEL_PER_CALL` (10,000,000 units in Milestone 1). Exhaustion traps with
  `Trap::OutOfFuel`, reported as `WasmExecutionException`; the store remains usable and the next
  call gets a full budget again.
- **Panic safety:** every JNI export runs inside `std::panic::catch_unwind`. Any error or panic is
  converted to a pending `dev.wasmcore.WasmExecutionException` via `env.throw_new(...)` and the
  export returns a neutral value (`0` / `false` / `null` / nothing). Poisoned Rust locks are
  recovered instead of re-panicking.
- **No host functions yet:** the linker is empty, so modules that import anything fail to
  instantiate with a clear `WasmExecutionException`.
- **Size-optimized release profile:** `strip = true`, `lto = "thin"`, `codegen-units = 1` in
  `rust-runtime/Cargo.toml`. JNI exports remain in the dynamic symbol table.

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
| Fabric, Quilt | `fabric.mod.json` | `schemaVersion: 1`, `id: "wasmcore"`, `version: "${version}"`, `name: "WasmCore"`, `license: "MIT"`, `environment: "*"`, no `entrypoints`, `custom.modmenu.badges: ["library"]`. |
| NeoForge | `META-INF/neoforge.mods.toml` | `modLoader = "lowcodefml"`, `loaderVersion = "[1,)"`, `license = "MIT"`, `[[mods]]` with `modId = "wasmcore"`, `version = "${version}"`, `displayName = "WasmCore"`, description. |
| Forge (1.20.x+) | `META-INF/mods.toml` | Same `lowcodefml` setup and the same `[[mods]]` fields. |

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

25 tests: 15 in `WasmCoreIntegrationTest` (against real `example-wasm` binaries built for
`wasm32-unknown-unknown`, plus one raw WAT fixture) and 10 in `NativeLoaderTest`.

`WasmCoreIntegrationTest`:

1. **Load + call** – native library loads; `add(10, 32) == 42`; unique handles; independent modules.
2. **Hot reload** – `hotReload()` swaps a `v1` file for a `v2` binary (`add(10, 32)` changes from
   42 to 43, `bytes_xor` key changes) while the `WasmModule` object and handle stay the same;
   failed reload keeps the old instance; swapping in a valid module with different exports works;
   reload can be repeated.
3. **Traps** – `trap_div(42, 0)` (Rust's checked `/` panics, which with `panic = "abort"` becomes a
   wasm `unreachable` trap), `trap_unreachable`, and a raw `i32.div_s` WAT fixture
   (`rawIntegerDivisionByZeroTrapsWithDivideByZero`, trap message "integer divide by zero") all
   throw `WasmExecutionException`; the JVM keeps running and the module still works afterwards.
4. **Fuel limit** – `spin_forever` (an infinite loop) is terminated by Wasmtime fuel and throws
   `WasmExecutionException`; subsequent calls work.
5. **Byte buffers** – 64 KiB round trip through `callBytes`, plus empty input.
6. **Lifecycle and errors** – idempotent `close()`, use-after-close, invalid/truncated/missing
   files, missing exports, wrong signatures.
7. **Concurrency** – 400 calls from 8 threads across two modules.

`NativeLoaderTest` covers OS/architecture normalization (`amd64`/`x86_64` → `x86_64`,
`aarch64`/`arm64` → `aarch64`, macOS vs Windows ordering), exact resource-path resolution for all
five platforms, `UnsupportedOperationException` for unsupported combinations and for a missing
bundled resource (message names the detected OS, architecture and expected `/natives/...` path),
and loading the bundled native runtime.

### Rust unit tests (`rust-runtime/src/lib.rs`)

`cargo test --manifest-path rust-runtime/Cargo.toml` exercises load/reload/unload/call/fuel/trap
paths using inline WAT modules, with no JVM required (11 tests).

### Example wasm (`example-wasm/`)

- `v1` (default features): `add(a, b) = a + b`, `bytes_xor` key `0xAA`.
- `v2` (`--features v2`): `add(a, b) = a + b + 1`, `bytes_xor` key `0x55`.
- Both export `add`, `trap_div`, `trap_unreachable`, `spin_forever`, `wasmcore_alloc`,
  `bytes_xor` and `memory`.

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
   - verifies the JAR (shell step): `jar tf` asserts all five native libraries and the three
     metadata files plus `MANIFEST.MF` are present, checks there is no unexpanded `${version}`,
     checks `Automatic-Module-Name: dev.wasmcore`, then runs
     `./gradlew verifyJar -PskipCargoBuild=true -PrequireAllNatives=true` for JSON/TOML/manifest
     validation;
   - runs `./gradlew test -PskipCargoBuild=true` on Linux x86_64 to confirm the packaged
     `linux-x86_64` native loads and all JUnit tests pass;
   - uploads the final `wasmcore-<version>.jar` as the `wasmcore-jar` workflow artifact.

---

## Milestone 1 scope and what comes next

**Implemented:** singleton fuel-enabled Wasmtime engine, thread-safe handle table, `load` /
`reload` / `unload`, `callInt`, `callBytes` (copied buffers), panic-safe JNI error mapping,
cross-platform native extraction/loading, universal multi-loader metadata and manifest, Gradle +
Cargo automation (dev and CI packaging modes) with JAR verification, GitHub Actions matrix CI,
Rust unit tests and JUnit 5 integration tests.

**Deliberately not implemented yet, with extension points in place:**

1. **Host functions** – register them in `rust-runtime/src/lib.rs::build_linker`; per-call host
   state goes in `StoreData` (passed as `Caller<'_, StoreData>` to closures). On the Java side
   this would add a callback registry (`GlobalRef`s / `JavaVM` attachment) and a high-level
   wrapper API. WASI, if wanted, would be a separate opt-in linker.
2. **Shared `DirectByteBuffer`** – a `callBytesShared` export taking a direct `ByteBuffer`
   address/length and reading/writing guest memory directly (or exposing guest memory as a
   direct buffer), removing the `byte[]` copies. The `Memory` handle is already fetched per call
   in `WasmInstance::call_bytes`.
3. **Per-module/global configuration** – `WasmInstance::fuel_limit` is already per instance; add
   `loadModule(Path, WasmConfig)` (fuel budget, optionally epoch-based wall-clock timeouts,
   memory limits, max instances) and surface `fuel_limit` in JNI.
4. **Richer call surface** – generic typed calls (`i32`/`i64`/`f32`/`f64` arguments and results,
   multi-value), module introspection (exports, memory size), and instance pooling per handle for
   parallel calls on the same module.
5. **Handle-lease refactor** – storing `Arc<Mutex<WasmInstance>>` in the map would let calls
   release the map lock before executing, so a long call on one module would not block
   `load`/`unload` on another. Milestone 1 keeps the specified
   `HashMap<i64, Mutex<WasmInstance>>` layout; calls are bounded by fuel so the window is small.
6. **Release publishing** – attach the CI-built universal JAR to GitHub releases on `v*` tags
   (signing/checksums), and smoke-test the JAR inside real Fabric/Quilt/NeoForge/Forge dev
   instances in CI.
