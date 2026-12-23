# WasmCore Fabric Example Mod

Run the Fabric example build with JDK 25 and Gradle 9.9.4 or later. Loom needs
JDK 25 to run, and the example uses a JDK 21 toolchain to produce Java 21
bytecode for Minecraft 1.21.4.

Standalone Fabric mod demonstrating:

- Depending on `dev.wasmcore:wasmcore:1.0.0` via `modImplementation` + Jar-in-Jar (`include`).
- Loading a WebAssembly module (WAT bytes) with fuel limit, timeout, memory limit, and opt-in `WasiOptions`.
- Registering `/wasmadd <a> <b>` to execute the guest function safely.
- Closing the module cleanly on `ServerLifecycleEvents.SERVER_STOPPING`.

## Usage

1. Publish WasmCore to your local Maven repository from the repository root:

   ```bash
   ./gradlew :java-lib:publishToMavenLocal
   ```

2. Build or launch the Fabric example mod (using a local Gradle installation or the repository wrapper):

   ```bash
   cd examples/fabric-mod
   ../../gradlew build
   ```
