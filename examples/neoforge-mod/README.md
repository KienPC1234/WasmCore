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

2. Launch the Minecraft 1.21.4 dev client from the same directory with JDK 21:

   ```bash
   ./gradlew -p examples/neoforge-mod runClient
   ```

   In Windows PowerShell, run `.\gradlew.bat -p examples/neoforge-mod runClient`.

3. Open a single-player test world and run `/wasmvisit 10 20 12` in chat. The expected result is `wasm visit checksum = 42`. Use `/wasmreload` to reload the guest.
