package dev.wasmcore;

import dev.wasmcore.internal.HostBindings;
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
 * <p>Per-module fuel budgets and Java host functions are configured with
 * {@link WasmModuleOptions}:
 * <pre>{@code
 * WasmModuleOptions options = WasmModuleOptions.defaults()
 *         .withFuelLimit(2_000_000)
 *         .withHostFunction("env", "host_add", (a, b) -> a + b);
 * try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
 *     int result = module.callInt("call_host_add", 20, 22);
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
     * Reads, compiles and instantiates a WebAssembly module from disk with the default
     * options ({@link WasmModuleOptions#defaults()}).
     *
     * @param wasmPath path to a {@code .wasm} file (Wasmtime also accepts WAT text)
     * @return a handle to the loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmExecutionException        if the file cannot be read, is not valid WebAssembly,
     *                                       cannot be instantiated (for example because an import
     *                                       has no matching host function), or the native runtime fails
     * @throws NullPointerException          if {@code wasmPath} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static WasmModule loadModule(Path wasmPath) {
        return loadModule(wasmPath, WasmModuleOptions.defaults());
    }

    /**
     * Reads, compiles and instantiates a WebAssembly module from disk with explicit
     * options: a per-call fuel budget and the Java host functions the guest may import.
     *
     * <p>The module is self-contained apart from the host functions declared in
     * {@code options}; any other import is rejected with a {@link WasmExecutionException}.
     *
     * @param wasmPath path to a {@code .wasm} file (Wasmtime also accepts WAT text)
     * @param options  per-module fuel budget and host-function bindings
     * @return a handle to the loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmExecutionException        if the file cannot be read, is not valid WebAssembly,
     *                                       cannot be instantiated, or the native runtime fails
     * @throws NullPointerException          if {@code wasmPath} or {@code options} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static WasmModule loadModule(Path wasmPath, WasmModuleOptions options) {
        Objects.requireNonNull(wasmPath, "wasmPath");
        Objects.requireNonNull(options, "options");
        Path absolutePath = wasmPath.toAbsolutePath().normalize();
        byte[] wasmBytes = readModuleBytes(absolutePath);
        NativeLoader.ensureLoaded();
        HostBindings bindings = HostBindings.of(options.hostFunctions());
        long handle = NativeBindings.load(
                wasmBytes,
                options.fuelLimit(),
                bindings.modules(),
                bindings.names(),
                bindings.callbacks());
        return new WasmModule(absolutePath, handle, options);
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
