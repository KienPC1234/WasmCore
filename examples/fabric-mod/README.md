# WasmCore Fabric Example Mod

Run the Fabric example build with JDK 25 and Gradle 9.9.4 or later. Loom needs
JDK 25 to run, and the example uses a JDK 21 toolchain to produce Java 21
bytecode for Minecraft 1.21.4.

Standalone Fabric mod demonstrating:

- Depending on `dev.wasmcore:wasmcore:1.0.0` via `modImplementation` + Jar-in-Jar (`include`).
- Loading an inline WebAssembly module with fuel, timeout and memory limits.
- Running WebAssembly from chat commands.
- Loading and hot-reloading a terrain generator from the Fabric config directory.

## Usage

1. Publish WasmCore to your local Maven repository from the repository root:

   ```bash
   ./gradlew :java-lib:publishToMavenLocal
   ```

2. Launch the Fabric dev client from the same directory:

   ```bash
   ./gradlew -p examples/fabric-mod runClient
   ```

   In Windows PowerShell, run `.\gradlew.bat -p examples/fabric-mod runClient`.

3. Create or open a single-player test world and run `/wasmadd 10 32` in chat. The expected result is `wasm add(10, 32) = 42`.

### Terrain and hot reload

Build and install the optional terrain module from the repository root:

```bash
./gradlew :benchmarks:buildTerrainWasm
mkdir -p examples/fabric-mod/run/config/wasmcore
cp benchmarks/terrain-wasm/target/wasm32-unknown-unknown/release/terrain_wasm.wasm \
  examples/fabric-mod/run/config/wasmcore/
```

Enable commands in a disposable test world. `/wasmterrain` places generated blocks in the chunk around you. Use `/wasmreload` after replacing the `.wasm` file.
