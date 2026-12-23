package dev.wasmcore;

import dev.wasmcore.internal.NativeBindings;

import java.nio.file.Path;
import java.util.Objects;
import java.util.concurrent.atomic.AtomicLong;

/**
 * A loaded WebAssembly module backed by a native WasmCore handle.
 *
 * <p>Instances are created by {@link WasmCore#loadModule(Path)} and own a native
 * resource, so they must be closed (preferably with try-with-resources):
 * <pre>{@code
 * try (WasmModule module = WasmCore.loadModule(path)) {
 *     module.callInt("add", 10, 32);
 *     module.hotReload(); // picks up a new binary from the same path
 * }
 * }</pre>
 *
 * <h2>Thread safety</h2>
 * <p>A module may be shared between threads. Calls on the same module are serialized
 * by the native per-instance lock; calls on different modules run concurrently.
 * {@link #hotReload()} and {@link #close()} wait for in-flight calls on the same
 * module to finish. Closing a module while another thread is calling it is safe but
 * racy by nature: the in-flight call may complete or fail with a
 * {@link WasmExecutionException} for the now-unknown handle.
 *
 * <h2>Fuel and traps</h2>
 * <p>Every call receives a fresh fuel budget from the native runtime. Guest traps and
 * fuel exhaustion are reported as {@link WasmExecutionException}; the module remains
 * usable afterwards.
 */
public final class WasmModule implements AutoCloseable {

    /** Sentinel stored in {@link #handle} once the module has been closed. */
    private static final long CLOSED = 0L;

    private final Path wasmPath;
    private final AtomicLong handle;

    WasmModule(Path wasmPath, long handle) {
        this.wasmPath = Objects.requireNonNull(wasmPath, "wasmPath");
        if (handle == CLOSED) {
            throw new IllegalArgumentException("handle must not be 0");
        }
        this.handle = new AtomicLong(handle);
    }

    /**
     * Calls an exported function with signature {@code (i32, i32) -> i32}.
     *
     * @param funcName name of the exported function
     * @param a        first {@code i32} argument
     * @param b        second {@code i32} argument
     * @return the {@code i32} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel, or the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public int callInt(String funcName, int a, int b) {
        Objects.requireNonNull(funcName, "funcName");
        return NativeBindings.callInt(requireOpenHandle(), funcName, a, b);
    }

    /**
     * Calls an exported byte-buffer function with signature {@code (i32, i32) -> i64}.
     *
     * <p>See the WasmCore README for the full byte-buffer ABI. In short: the module
     * exports linear memory as {@code memory}, exports
     * {@code wasmcore_alloc(i32) -> i32} to provide space for non-empty input, and the
     * called function returns a packed descriptor {@code (ptr << 32) | len} pointing at
     * its output bytes.
     *
     * @param funcName name of the exported function
     * @param input    bytes copied into guest memory for the call (may be empty)
     * @return a fresh Java array containing the output bytes
     * @throws WasmExecutionException if the module lacks the required exports, the
     *                                function traps, runs out of fuel, returns an
     *                                out-of-bounds buffer, or the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed
     * @throws NullPointerException   if any argument is {@code null}
     */
    public byte[] callBytes(String funcName, byte[] input) {
        Objects.requireNonNull(funcName, "funcName");
        Objects.requireNonNull(input, "input");
        return NativeBindings.callBytes(requireOpenHandle(), funcName, input);
    }

    /**
     * Re-reads the module file from disk and atomically swaps the running instance
     * behind this module's handle.
     *
     * <p>This module object and its handle stay the same; only the guest code, memory
     * and globals are replaced. The new binary is compiled before the existing instance
     * is touched, so if compilation or instantiation fails a
     * {@link WasmExecutionException} is thrown and the previously loaded instance keeps
     * running unchanged.
     *
     * @return {@code true} if the instance was swapped; {@code false} if the native
     *         handle was no longer loaded (for example it was unloaded elsewhere)
     * @throws WasmExecutionException if the file cannot be read or the new bytes are not
     *                                a valid instantiable WebAssembly module
     * @throws IllegalStateException  if this module has been closed
     */
    public boolean hotReload() {
        long currentHandle = requireOpenHandle();
        byte[] wasmBytes = WasmCore.readModuleBytes(wasmPath);
        return NativeBindings.reload(currentHandle, wasmBytes);
    }

    /**
     * Unloads the native instance and releases its Wasmtime store.
     *
     * <p>Calling {@code close()} more than once is harmless; only the first call
     * reaches the native runtime. After closing, every other method throws
     * {@link IllegalStateException}.
     */
    @Override
    public void close() {
        long previous = handle.getAndSet(CLOSED);
        if (previous != CLOSED) {
            NativeBindings.unload(previous);
        }
    }

    /**
     * Returns whether this module has been closed.
     *
     * @return {@code true} after {@link #close()} has been called
     */
    public boolean isClosed() {
        return handle.get() == CLOSED;
    }

    /**
     * Returns the opaque native handle of this module. Handles are never reused, so a
     * stale handle can never address a newer module.
     *
     * @return the native handle
     * @throws IllegalStateException if this module has been closed
     */
    public long handle() {
        return requireOpenHandle();
    }

    /**
     * Returns the absolute path this module was loaded from and reloads from.
     *
     * @return the module file path
     */
    public Path path() {
        return wasmPath;
    }

    private long requireOpenHandle() {
        long current = handle.get();
        if (current == CLOSED) {
            throw new IllegalStateException("WasmModule is closed: " + wasmPath);
        }
        return current;
    }

    @Override
    public String toString() {
        long current = handle.get();
        return "WasmModule[path=" + wasmPath + ", "
                + (current == CLOSED ? "closed" : "handle=" + current) + "]";
    }
}
