package dev.wasmcore;

import dev.wasmcore.internal.HostBindings;
import dev.wasmcore.internal.NativeBindings;

import java.util.Objects;
import java.util.concurrent.atomic.AtomicLong;

/**
 * A compiled WebAssembly module that can instantiate any number of independent
 * {@link WasmModule}s. Compilation builds the artifact for the selected fuel and
 * debug modes. The first instance requesting a different mode builds that variant,
 * which subsequent instances with matching modes reuse.
 *
 * <p>Compiled modules are created with {@link WasmCore#compileModule(java.nio.file.Path)}
 * or {@link WasmCore#compileModule(byte[])}:
 * <pre>{@code
 * try (CompiledModule compiled = WasmCore.compileModule(Path.of("worker.wasm"))) {
 *     // Each instance has its own memory, globals, fuel budget, deadline and host bindings,
 *     // and can be called concurrently from different threads.
 *     try (WasmModule first = compiled.newInstance();
 *          WasmModule second = compiled.newInstance()) {
 *         ...
 *     }
 * }
 * }</pre>
 *
 * <p>Instances created from a compiled module are in-memory modules: they have no
 * {@link WasmModule#path() path} and {@link WasmModule#hotReload()} throws
 * {@link IllegalStateException}; use {@link WasmModule#hotReload(byte[])} to swap guest
 * code or load from a file to get path-based hot reload. Closing the compiled module
 * releases its native compiled-module handle; instances created earlier keep working.
 *
 * <p>This class is thread-safe. Using {@link #newInstance} concurrently with
 * {@link #close()} is racy by nature: the call may fail with a
 * {@link WasmExecutionException} for the released compiled handle.
 */
public final class CompiledModule implements AutoCloseable {

    private static final long CLOSED = 0L;

    private final AtomicLong handle;

    CompiledModule(long handle) {
        if (handle == CLOSED) {
            throw new IllegalArgumentException("handle must not be 0");
        }
        this.handle = new AtomicLong(handle);
    }

    /**
     * Instantiates a new independent module with default options.
     *
     * @return a new module instance owned by the caller
     * @throws WasmLoadException             if instantiation fails (missing host binding,
     *                                       initial memory over the limit, trapping start
     *                                       function, ...)
     * @throws WasmExecutionException        if the compiled handle was released or the
     *                                       native runtime fails
     * @throws IllegalStateException         if this compiled module has been closed
     */
    public WasmModule newInstance() {
        return newInstance(WasmModuleOptions.defaults());
    }

    /**
     * Instantiates a new independent module with explicit options: per-call fuel budget,
     * wall-clock timeout, linear-memory limit and host-function bindings.
     *
     * @param options per-instance limits and host-function bindings
     * @return a new module instance owned by the caller
     * @throws WasmLoadException             if instantiation fails (missing host binding,
     *                                       initial memory over the limit, trapping start
     *                                       function, ...)
     * @throws WasmExecutionException        if the compiled handle was released or the
     *                                       native runtime fails
     * @throws IllegalStateException         if this compiled module has been closed
     * @throws NullPointerException          if {@code options} is {@code null}
     */
    public WasmModule newInstance(WasmModuleOptions options) {
        Objects.requireNonNull(options, "options");
        long compiledHandle = requireOpenHandle();
        HostBindings bindings = HostBindings.of(options.hostFunctions());
        WasiOptions wasi = options.wasiOptions().orElse(null);
        String[] empty = new String[0];
        String[] wasiArgs = wasi == null ? empty : wasi.args().toArray(String[]::new);
        String[] wasiEnvKeys = wasi == null ? empty : wasi.env().keySet().toArray(String[]::new);
        String[] wasiEnvValues = wasi == null ? empty : wasi.env().values().toArray(String[]::new);
        long moduleHandle = NativeBindings.instantiateCompiled(
                compiledHandle,
                options.fuelLimit(),
                options.timeoutMillis(),
                options.memoryLimitBytes(),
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
                options.debugInfo());
        return new WasmModule(null, moduleHandle, options, bindings);
    }

    /**
     * Returns whether this compiled module has been closed.
     *
     * @return {@code true} after {@link #close()} has been called
     */
    public boolean isClosed() {
        return handle.get() == CLOSED;
    }

    /**
     * Returns the opaque native handle of this compiled module.
     *
     * @return the native handle
     * @throws IllegalStateException if this compiled module has been closed
     */
    public long handle() {
        return requireOpenHandle();
    }

    /**
     * Releases the native compiled module. Instances already created from it keep
     * working. Calling {@code close()} more than once is harmless.
     */
    @Override
    public void close() {
        long previous = handle.getAndSet(CLOSED);
        if (previous != CLOSED) {
            NativeBindings.releaseCompiled(previous);
        }
    }

    private long requireOpenHandle() {
        long current = handle.get();
        if (current == CLOSED) {
            throw new IllegalStateException("CompiledModule is closed");
        }
        return current;
    }

    @Override
    public String toString() {
        long current = handle.get();
        return "CompiledModule[" + (current == CLOSED ? "closed" : "handle=" + current) + "]";
    }
}
