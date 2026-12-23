package dev.wasmcore;

import dev.wasmcore.internal.HostBindings;
import dev.wasmcore.internal.NativeBindings;
import dev.wasmcore.internal.NativeLoader;

import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Objects;

/**
 * Entry point for loading, compiling and instantiating WebAssembly modules through the
 * WasmCore native runtime.
 *
 * <p>Example:
 * <pre>{@code
 * try (WasmModule module = WasmCore.loadModule(Path.of("example.wasm"))) {
 *     int answer = module.callInt("add", 10, 32); // 42
 * }
 * }</pre>
 *
 * <p>Per-module limits and Java host functions are configured with
 * {@link WasmModuleOptions}:
 * <pre>{@code
 * WasmModuleOptions options = WasmModuleOptions.defaults()
 *         .withFuelLimit(2_000_000)
 *         .withTimeout(Duration.ofMillis(500))
 *         .withHostFunction("env", "host_add", (a, b) -> a + b);
 * try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
 *     int result = module.callInt("call_host_add", 20, 22);
 * }
 * }</pre>
 *
 * <p>Modules that are embedded in a mod JAR can be loaded directly from memory with
 * {@link #loadModule(byte[])}, and binaries that are instantiated repeatedly can be
 * compiled once with {@link #compileModule(byte[])} and instantiated many times through
 * {@link CompiledModule#newInstance(WasmModuleOptions)} without recompiling.
 *
 * <p>The native runtime ({@code mc_wasm_runtime}) is extracted from the JAR and loaded
 * exactly once per class loader, on the first call to any method here. Modules are
 * referenced through opaque {@code long} handles owned by the native runtime; Java code
 * never handles native pointers.
 *
 * <p>WasmCore is a pure library: it has no dependency on Minecraft, Fabric, Quilt,
 * NeoForge or Forge APIs and can be used from any Java 21 application as well as from
 * mods on all of those loaders.
 */
public final class WasmCore {

    private WasmCore() {
    }

    // ------------------------------------------------------------------
    // loadModule(Path)
    // ------------------------------------------------------------------

    /**
     * Reads, compiles and instantiates a WebAssembly module from disk with the default
     * options ({@link WasmModuleOptions#defaults()}).
     *
     * @param wasmPath path to a {@code .wasm} file (Wasmtime also accepts WAT text)
     * @return a handle to the loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmLoadException             if the file cannot be read, is larger than the
     *                                       configured limit, is not valid WebAssembly, or cannot
     *                                       be instantiated (missing host binding, initial memory
     *                                       over the limit, trapping start function, ...)
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmPath} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static WasmModule loadModule(Path wasmPath) {
        return loadModule(wasmPath, WasmModuleOptions.defaults());
    }

    /**
     * Reads, compiles and instantiates a WebAssembly module from disk with explicit
     * options: per-call fuel budget, wall-clock timeout, linear-memory limit, maximum
     * module size and the Java host functions the guest may import.
     *
     * <p>The file is read from disk immediately; later {@link WasmModule#hotReload()}
     * calls re-read the same path.
     *
     * @param wasmPath path to a {@code .wasm} file (Wasmtime also accepts WAT text)
     * @param options  per-module limits and host-function bindings
     * @return a handle to the loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmLoadException             if the file cannot be read, is too large, is not
     *                                       valid WebAssembly, cannot be instantiated, or exceeds
     *                                       the memory limit during instantiation
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmPath} or {@code options} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static WasmModule loadModule(Path wasmPath, WasmModuleOptions options) {
        Objects.requireNonNull(wasmPath, "wasmPath");
        Objects.requireNonNull(options, "options");
        Path absolutePath = wasmPath.toAbsolutePath().normalize();
        return loadModuleInternal(absolutePath, readModuleBytes(absolutePath), options);
    }

    // ------------------------------------------------------------------
    // loadModule(byte[])
    // ------------------------------------------------------------------

    /**
     * Loads a WebAssembly module from memory with the default options, for example bytes
     * read from a resource inside a mod JAR.
     *
     * <p>Modules loaded this way have no file to reload from: use
     * {@link WasmModule#hotReload(byte[])} to swap in new bytes, or load from a
     * {@link Path} to use {@link WasmModule#hotReload()}.
     *
     * @param wasmBytes the WebAssembly binary (or WAT text); the array is not retained
     * @return a handle to the loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmLoadException             if the bytes are too large, not valid WebAssembly
     *                                       or cannot be instantiated
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmBytes} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static WasmModule loadModule(byte[] wasmBytes) {
        return loadModule(wasmBytes, WasmModuleOptions.defaults());
    }

    /**
     * Loads a WebAssembly module from memory with explicit options. See
     * {@link #loadModule(byte[])} and {@link #loadModule(Path, WasmModuleOptions)}.
     *
     * @param wasmBytes the WebAssembly binary (or WAT text); the array is not retained
     * @param options   per-module limits and host-function bindings
     * @return a handle to the loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmLoadException             if the bytes are too large, not valid WebAssembly
     *                                       or cannot be instantiated
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmBytes} or {@code options} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static WasmModule loadModule(byte[] wasmBytes, WasmModuleOptions options) {
        Objects.requireNonNull(wasmBytes, "wasmBytes");
        Objects.requireNonNull(options, "options");
        return loadModuleInternal(null, wasmBytes, options);
    }

    private static WasmModule loadModuleInternal(Path wasmPath, byte[] wasmBytes, WasmModuleOptions options) {
        NativeLoader.ensureLoaded();
        HostBindings bindings = HostBindings.of(options.hostFunctions());
        WasiOptions wasi = options.wasiOptions().orElse(null);
        String[] empty = new String[0];
        String[] wasiArgs = wasi == null ? empty : wasi.args().toArray(String[]::new);
        String[] wasiEnvKeys = wasi == null ? empty : wasi.env().keySet().toArray(String[]::new);
        String[] wasiEnvValues = wasi == null ? empty : wasi.env().values().toArray(String[]::new);
        long handle = NativeBindings.load(
                wasmBytes,
                options.fuelLimit(),
                options.timeoutMillis(),
                options.memoryLimitBytes(),
                options.maxModuleBytes(),
                bindings.modules(),
                bindings.names(),
                bindings.kinds(),
                bindings.callbacks(),
                bindings.paramSignatures(),
                bindings.resultSignatures(),
                wasi != null,
                wasiArgs,
                wasiEnvKeys,
                wasiEnvValues,
                wasi != null && wasi.captureOutput(),
                wasi == null ? 0 : wasi.maxOutputBytes(),
                wasi != null && wasi.allowClock(),
                wasi != null && wasi.allowRandom(),
                wasi == null ? null : wasi.onStdout().orElse(null),
                wasi == null ? null : wasi.onStderr().orElse(null),
                options.cacheDirectory().map(Path::toString).orElse(null),
                options.debugInfo());
        return new WasmModule(wasmPath, handle, options);
    }

    // ------------------------------------------------------------------
    // compileModule: compile once, instantiate many times
    // ------------------------------------------------------------------

    /**
     * Compiles a WebAssembly module file once so that independent instances can be created
     * from it with {@link CompiledModule#newInstance()} without recompiling.
     *
     * @param wasmPath path to a {@code .wasm} file (or WAT text)
     * @return a compiled module; the caller owns it and must {@link CompiledModule#close() close} it
     * @throws WasmLoadException             if the file cannot be read, is too large or is not
     *                                       valid WebAssembly
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmPath} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static CompiledModule compileModule(Path wasmPath) {
        return compileModule(wasmPath, WasmModuleOptions.defaults());
    }

    /**
     * Compiles a WebAssembly module file once. Only
     * {@link WasmModuleOptions#maxModuleBytes()} is taken from {@code options} for the
     * compile step; limits and host bindings are supplied when instantiating through
     * {@link CompiledModule#newInstance(WasmModuleOptions)}.
     *
     * @param wasmPath path to a {@code .wasm} file (or WAT text)
     * @param options  options whose {@code maxModuleBytes} bounds the accepted input size
     * @return a compiled module; the caller owns it and must {@link CompiledModule#close() close} it
     * @throws WasmLoadException             if the file cannot be read, is too large or is not
     *                                       valid WebAssembly
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmPath} or {@code options} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static CompiledModule compileModule(Path wasmPath, WasmModuleOptions options) {
        Objects.requireNonNull(wasmPath, "wasmPath");
        Objects.requireNonNull(options, "options");
        return compileModuleInternal(readModuleBytes(wasmPath.toAbsolutePath().normalize()), options);
    }

    /**
     * Compiles WebAssembly bytes once so that independent instances can be created from it
     * with {@link CompiledModule#newInstance()} without recompiling.
     *
     * @param wasmBytes the WebAssembly binary (or WAT text)
     * @return a compiled module; the caller owns it and must {@link CompiledModule#close() close} it
     * @throws WasmLoadException             if the bytes are too large or not valid WebAssembly
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmBytes} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static CompiledModule compileModule(byte[] wasmBytes) {
        return compileModule(wasmBytes, WasmModuleOptions.defaults());
    }

    /**
     * Compiles WebAssembly bytes once. Only {@link WasmModuleOptions#maxModuleBytes()} is
     * taken from {@code options} for the compile step.
     *
     * @param wasmBytes the WebAssembly binary (or WAT text)
     * @param options   options whose {@code maxModuleBytes} bounds the accepted input size
     * @return a compiled module; the caller owns it and must {@link CompiledModule#close() close} it
     * @throws WasmLoadException             if the bytes are too large or not valid WebAssembly
     * @throws WasmExecutionException        if the native runtime fails in another way
     * @throws NullPointerException          if {@code wasmBytes} or {@code options} is {@code null}
     * @throws UnsupportedOperationException if the current platform or architecture has no
     *                                       bundled native runtime (only on first load)
     */
    public static CompiledModule compileModule(byte[] wasmBytes, WasmModuleOptions options) {
        Objects.requireNonNull(wasmBytes, "wasmBytes");
        Objects.requireNonNull(options, "options");
        return compileModuleInternal(wasmBytes, options);
    }

    private static CompiledModule compileModuleInternal(byte[] wasmBytes, WasmModuleOptions options) {
        NativeLoader.ensureLoaded();
        long compiledHandle = NativeBindings.compile(
                wasmBytes,
                options.maxModuleBytes(),
                options.cacheDirectory().map(Path::toString).orElse(null),
                options.debugInfo());
        return new CompiledModule(compiledHandle);
    }

    // ------------------------------------------------------------------
    // loadResource / compileResource: zero-boilerplate classpath loading
    // ------------------------------------------------------------------

    /**
     * Loads and instantiates a WebAssembly module bundled on the classpath with default
     * options.
     *
     * @param loader       class loader owning the resource
     * @param resourcePath resource path (with or without a leading {@code '/'})
     * @return a loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmLoadException    if the resource is missing, unreadable, invalid, or cannot be instantiated
     * @throws NullPointerException if {@code loader} or {@code resourcePath} is {@code null}
     */
    public static WasmModule loadResource(ClassLoader loader, String resourcePath) {
        return loadResource(loader, resourcePath, WasmModuleOptions.defaults());
    }

    /**
     * Loads and instantiates a WebAssembly module bundled on the classpath with explicit
     * options.
     *
     * @param loader       class loader owning the resource
     * @param resourcePath resource path (with or without a leading {@code '/'})
     * @param options      per-module limits and host-function bindings
     * @return a loaded module; the caller owns it and must {@link WasmModule#close() close} it
     * @throws WasmLoadException    if the resource is missing, unreadable, invalid, or cannot be instantiated
     * @throws NullPointerException if any argument is {@code null}
     */
    public static WasmModule loadResource(
            ClassLoader loader,
            String resourcePath,
            WasmModuleOptions options) {
        Objects.requireNonNull(loader, "loader");
        Objects.requireNonNull(resourcePath, "resourcePath");
        Objects.requireNonNull(options, "options");
        return loadModuleInternal(null, readResourceBytes(loader, resourcePath), options);
    }

    /**
     * Compiles a WebAssembly module bundled on the classpath once so multiple independent
     * instances can be created from it via {@link CompiledModule#newInstance()}.
     *
     * @param loader       class loader owning the resource
     * @param resourcePath resource path (with or without a leading {@code '/'})
     * @return a compiled module; the caller owns it and must {@link CompiledModule#close() close} it
     * @throws WasmLoadException    if the resource is missing, unreadable, oversized, or invalid
     * @throws NullPointerException if {@code loader} or {@code resourcePath} is {@code null}
     */
    public static CompiledModule compileResource(ClassLoader loader, String resourcePath) {
        return compileResource(loader, resourcePath, WasmModuleOptions.defaults());
    }

    /**
     * Compiles a WebAssembly module bundled on the classpath once. Only
     * {@link WasmModuleOptions#maxModuleBytes()} and
     * {@link WasmModuleOptions#cacheDirectory()} are used for the compile step.
     *
     * @param loader       class loader owning the resource
     * @param resourcePath resource path (with or without a leading {@code '/'})
     * @param options      options controlling size limit and optional AOT cache directory
     * @return a compiled module; the caller owns it and must {@link CompiledModule#close() close} it
     * @throws WasmLoadException    if the resource is missing, unreadable, oversized, or invalid
     * @throws NullPointerException if any argument is {@code null}
     */
    public static CompiledModule compileResource(
            ClassLoader loader,
            String resourcePath,
            WasmModuleOptions options) {
        Objects.requireNonNull(loader, "loader");
        Objects.requireNonNull(resourcePath, "resourcePath");
        Objects.requireNonNull(options, "options");
        return compileModuleInternal(readResourceBytes(loader, resourcePath), options);
    }

    /**
     * Ensures the native runtime is loaded and returns a snapshot of its version,
     * detected platform, embedded Wasmtime version, and extracted native library path.
     *
     * @return immutable runtime diagnostics suitable for startup or crash logs
     */
    public static WasmRuntimeInfo runtimeInfo() {
        NativeLoader.ensureLoaded();
        String version = WasmCore.class.getPackage().getImplementationVersion();
        if (version == null || version.isBlank()) {
            version = "dev";
        }
        String wasmtimeVersion = NativeBindings.wasmtimeVersion();
        if (wasmtimeVersion == null || wasmtimeVersion.isBlank()) {
            wasmtimeVersion = "unknown";
        }
        return new WasmRuntimeInfo(
                version,
                NativeLoader.loadedOs(),
                NativeLoader.loadedArch(),
                wasmtimeVersion,
                NativeLoader.loadedLibraryPath());
    }

    /**
     * Reads all bytes of a classpath resource, translating missing resources and I/O
     * failures into {@link WasmLoadException}.
     */
    static byte[] readResourceBytes(ClassLoader loader, String resourcePath) {
        String normalized = resourcePath.startsWith("/") ? resourcePath.substring(1) : resourcePath;
        try (InputStream in = loader.getResourceAsStream(normalized)) {
            if (in == null) {
                throw new WasmLoadException(
                        "WebAssembly resource not found on classpath: " + resourcePath);
            }
            return in.readAllBytes();
        } catch (IOException e) {
            throw new WasmLoadException(
                    "Failed to read WebAssembly resource: " + resourcePath, e);
        }
    }

    /**
     * Reads all bytes of a module file, translating I/O failures into
     * {@link WasmLoadException}.
     */
    static byte[] readModuleBytes(Path wasmPath) {
        try {
            return Files.readAllBytes(wasmPath);
        } catch (IOException e) {
            throw new WasmLoadException("Failed to read WebAssembly module: " + wasmPath, e);
        }
    }
}
