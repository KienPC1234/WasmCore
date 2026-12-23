# WasmCore NeoForge Example Mod

Standalone NeoForge mod demonstrating:

- Depending on `dev.wasmcore:wasmcore:1.0.0` via `implementation` + `jarJar`.
- Registering a dynamic-signature host function `mc.record_pos(i32, i32, i32) -> i32`.
- Executing `/wasmvisit <x> <y> <z>` and `/wasmreload` commands.
- Closing the module cleanly on `ServerStoppingEvent`.

## Usage

1. Publish WasmCore to your local Maven repository from the repository root:

   ```bash
   ./gradlew :java-lib:publishToMavenLocal
   ```

2. Build or launch the NeoForge example mod:

   ```bash
   cd examples/neoforge-mod
   ../../gradlew build
   ```
