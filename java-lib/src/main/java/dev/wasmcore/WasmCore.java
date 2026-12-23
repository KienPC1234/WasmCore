package dev.wasmcore;

import dev.wasmcore.internal.NativeBindings;
import dev.wasmcore.internal.NativeLoader;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Objects;

/**
 * Entry point for loading WebAssembly modules through the WasmCore native runtime.
 *
 * <p>Example:
 * <pre>{@code
 * try (WasmModule module = WasmCore.loadModule(Path.of("example.wasm"))) {
 *     int answer = module.callInt("add", 10, 32); // 42
 * }
 * }</pre>
 *
 * <p>The native runtime ({@code mc_wasm_runtime}) is extracted from the JAR and loaded
 * exactly once per class loader, on the first call to {@link #loadModule(Path)}.
 * Modules are referenced through opaque {@code long} handles owned by the native
 * runtime; Java code never handles native pointers.
 *
 * <p>WasmCore is a pure library: it has no dependency on Minecraft, Fabric, Quilt,
 * NeoForge or Forge APIs and can be used from any Java 21 application as well as from
 * mods on all of those loaders.
 */
public final class WasmCore {

    private WasmCore() {
    }

    /**
     * Reads, compiles and instantiates a WebAssembly module from disk.
     *
     * <p>The file is read eagerly and must contain a self-contained module (no host
     * functions are provided in this milestone, so modules with imports are rejected
     * with a {@link WasmExecutionException}).
     *
     * @param wasmPath path to a {@code .wasm} file
     * @return a handle to the loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmExecutionException     if the file cannot be read, is not valid WebAssembly,
     *                                    cannot be instantiated, or the native runtime fails
     * @throws NullPointerException       if {@code wasmPath} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                    bundled native runtime (only on first load)
     */
    public static WasmModule loadModule(Path wasmPath) {
        Objects.requireNonNull(wasmPath, "wasmPath");
        Path absolutePath = wasmPath.toAbsolutePath().normalize();
        byte[] wasmBytes = readModuleBytes(absolutePath);
        NativeLoader.ensureLoaded();
        long handle = NativeBindings.load(wasmBytes);
        return new WasmModule(absolutePath, handle);
    }

    /**
     * Reads all bytes of a module file, translating I/O failures into
     * {@link WasmExecutionException}.
     */
    static byte[] readModuleBytes(Path wasmPath) {
        try {
            return Files.readAllBytes(wasmPath);
        } catch (IOException e) {
            throw new WasmExecutionException("Failed to read WebAssembly module: " + wasmPath, e);
        }
    }
}
