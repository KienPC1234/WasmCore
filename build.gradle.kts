// Root build script for the WasmCore monorepo.
//
// Modules:
//   rust-runtime/  Rust cdylib (Wasmtime + JNI) built by Cargo, shipped as mc_wasm_runtime.*
//   example-wasm/  Rust wasm32-unknown-unknown test fixture built by Cargo
//   example-wasi/  Rust wasm32-wasip1 test fixture built by Cargo
//   java-lib/      Pure Java 21 library mod (Gradle project :java-lib), built by this build
//
// Only :java-lib is a Gradle project; the three Cargo crates are driven by Exec tasks
// declared in java-lib/build.gradle.kts. The published artifact is the universal
// wasmcore-<version>.jar, which carries loader metadata for Fabric, Quilt, NeoForge
// and Forge plus native runtimes for all supported platforms.

allprojects {
    group = "dev.wasmcore"
    version = "1.0.0"
}
