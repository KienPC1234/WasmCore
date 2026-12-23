package dev.wasmcore;

import dev.wasmcore.internal.HostBindings;
import dev.wasmcore.internal.NativeBindings;

import java.nio.ByteBuffer;
import java.nio.file.Path;
import java.util.HashSet;
import java.util.Objects;
import java.util.Set;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Supplier;

/**
 * A loaded WebAssembly module backed by a native WasmCore handle.
 *
 * <p>Instances are created by {@link WasmCore#loadModule(Path)} or
 * {@link WasmCore#loadModule(Path, WasmModuleOptions)} and own a native resource, so
 * they must be closed (preferably with try-with-resources):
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
 * <p>Every call receives a fresh fuel budget ({@link WasmModuleOptions#fuelLimit()}).
 * Guest traps, host-function failures and fuel exhaustion are reported as
 * {@link WasmExecutionException}; the module remains usable afterwards.
 *
 * <h2>Re-entrancy</h2>
 * <p>A host function runs on the thread that is executing its module. Calling back
 * into the same module from that host function would deadlock on the native instance
 * lock, so it is rejected with {@link IllegalStateException} (which surfaces as a
 * {@link WasmExecutionException} from the outer call). Calling a different module from
 * a host function is supported.
 */
public final class WasmModule implements AutoCloseable {

    /** Sentinel stored in {@link #handle} once the module has been closed. */
    private static final long CLOSED = 0L;

    /**
     * Handles currently executing on this thread (call, hot reload or close). Used to
     * reject re-entrant operations instead of deadlocking on the native instance lock.
     */
    private static final ThreadLocal<Set<Long>> ACTIVE_HANDLES =
            ThreadLocal.withInitial(HashSet::new);

    private final Path wasmPath;
    private final WasmModuleOptions options;
    private final HostBindings hostBindings;
    private final AtomicLong handle;

    WasmModule(Path wasmPath, long handle, WasmModuleOptions options) {
        this.wasmPath = Objects.requireNonNull(wasmPath, "wasmPath");
        this.options = Objects.requireNonNull(options, "options");
        this.hostBindings = HostBindings.of(options.hostFunctions());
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
     *                                traps, runs out of fuel, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public int callInt(String funcName, int a, int b) {
        Objects.requireNonNull(funcName, "funcName");
        long current = requireOpenHandle();
        return guarded(current, "callInt", () -> NativeBindings.callInt(current, funcName, a, b));
    }

    /**
     * Calls an exported function with signature {@code (i64, i64) -> i64}.
     *
     * @param funcName name of the exported function
     * @param a        first {@code i64} argument
     * @param b        second {@code i64} argument
     * @return the {@code i64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public long callLong(String funcName, long a, long b) {
        Objects.requireNonNull(funcName, "funcName");
        long current = requireOpenHandle();
        return guarded(current, "callLong", () -> NativeBindings.callLong(current, funcName, a, b));
    }

    /**
     * Calls an exported function with signature {@code (f64, f64) -> f64}.
     *
     * @param funcName name of the exported function
     * @param a        first {@code f64} argument
     * @param b        second {@code f64} argument
     * @return the {@code f64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public double callDouble(String funcName, double a, double b) {
        Objects.requireNonNull(funcName, "funcName");
        long current = requireOpenHandle();
        return guarded(current, "callDouble", () -> NativeBindings.callDouble(current, funcName, a, b));
    }

    /**
     * Reports whether the module exports a function or other item with the given name.
     *
     * @param name export name to look for (for example {@code "add"} or {@code "memory"})
     * @return {@code true} if the current instance exports that name
     * @throws WasmExecutionException if the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code name} is {@code null}
     */
    public boolean hasExport(String name) {
        Objects.requireNonNull(name, "name");
        long current = requireOpenHandle();
        return guarded(current, "hasExport", () -> NativeBindings.hasExport(current, name));
    }

    /**
     * Calls an exported byte-buffer function with signature {@code (i32, i32) -> i64},
     * returning the output as a new Java array.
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
     *                                function traps, runs out of fuel, a host function
     *                                fails, returns an out-of-bounds buffer, or the handle
     *                                is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if any argument is {@code null}
     */
    public byte[] callBytes(String funcName, byte[] input) {
        Objects.requireNonNull(funcName, "funcName");
        Objects.requireNonNull(input, "input");
        long current = requireOpenHandle();
        return guarded(current, "callBytes", () -> NativeBindings.callBytes(current, funcName, input));
    }

    /**
     * Calls an exported byte-buffer function with signature {@code (i32, i32) -> i64},
     * reading the input from and writing the output directly into <em>direct</em>
     * {@link ByteBuffer}s (typically created with {@link ByteBuffer#allocateDirect(int)}).
     *
     * <p>This avoids the intermediate Java arrays used by
     * {@link #callBytes(String, byte[])}: JNI hands the native runtime the buffers'
     * memory addresses, and the data is copied straight between those buffers and
     * guest linear memory. The guest ABI is identical.
     *
     * <p>Semantics:
     * <ul>
     *   <li>{@code input.position() .. input.limit()} is read; the input position is not
     *       modified. A read-only direct buffer is accepted.</li>
     *   <li>The output is written at {@code output.position()}; on success the output
     *       position is advanced by the number of bytes written. The output buffer must
     *       be direct and writable.</li>
     *   <li>Passing the same buffer for input and output works (the input region is
     *       staged before the overlapping output region is written).</li>
     *   <li>If the guest's result does not fit in {@code output.remaining()}, a
     *       {@link WasmExecutionException} is thrown and the output position is left
     *       unchanged.</li>
     * </ul>
     *
     * @param funcName name of the exported function
     * @param input    direct input buffer; its remaining bytes are passed to the guest
     * @param output   direct, writable output buffer receiving the guest's result
     * @return the number of bytes written into {@code output}
     * @throws WasmExecutionException if the guest call fails, returns an out-of-bounds
     *                                buffer, or returns more bytes than {@code output}
     *                                can hold
     * @throws IllegalArgumentException if either buffer is not direct, or {@code output}
     *                                  is read-only
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if any argument is {@code null}
     */
    public int callBytes(String funcName, ByteBuffer input, ByteBuffer output) {
        Objects.requireNonNull(funcName, "funcName");
        Objects.requireNonNull(input, "input");
        Objects.requireNonNull(output, "output");
        if (!input.isDirect()) {
            throw new IllegalArgumentException(
                    "input must be a direct ByteBuffer (create one with ByteBuffer.allocateDirect)");
        }
        if (!output.isDirect()) {
            throw new IllegalArgumentException(
                    "output must be a direct ByteBuffer (create one with ByteBuffer.allocateDirect)");
        }
        if (output.isReadOnly()) {
            throw new IllegalArgumentException("output ByteBuffer must be writable");
        }

        long current = requireOpenHandle();
        int inputOffset = input.position();
        int inputLength = input.remaining();
        int outputOffset = output.position();
        int outputLength = output.remaining();
        return guarded(current, "callBytes", () -> {
            int written = NativeBindings.callBytesDirect(
                    current, funcName, input, inputOffset, inputLength, output, outputOffset, outputLength);
            // Only advance the position once the native call has succeeded.
            output.position(outputOffset + written);
            return written;
        });
    }

    /**
     * Re-reads the module file from disk and atomically swaps the running instance
     * behind this module's handle, re-applying this module's {@link WasmModuleOptions}
     * (fuel budget and host-function bindings).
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
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     */
    public boolean hotReload() {
        long current = requireOpenHandle();
        byte[] wasmBytes = WasmCore.readModuleBytes(wasmPath);
        return guarded(current, "hotReload", () -> NativeBindings.reload(
                current,
                wasmBytes,
                options.fuelLimit(),
                hostBindings.modules(),
                hostBindings.names(),
                hostBindings.callbacks()));
    }

    /**
     * Unloads the native instance and releases its Wasmtime store (and any host-callback
     * references held by it).
     *
     * <p>Calling {@code close()} more than once is harmless; only the first call
     * reaches the native runtime. After closing, every other method throws
     * {@link IllegalStateException}. Closing a module from inside one of its own host
     * functions is rejected with {@link IllegalStateException} instead of deadlocking.
     */
    @Override
    public void close() {
        long current = handle.get();
        if (current == CLOSED) {
            return;
        }
        if (ACTIVE_HANDLES.get().contains(current)) {
            throw new IllegalStateException("Re-entrant close of WasmModule handle " + current
                    + " is not supported while the module is executing on this thread");
        }
        long previous = handle.getAndSet(CLOSED);
        if (previous != CLOSED) {
            NativeBindings.unload(previous);
        }
    }

    /**
     * Returns the options this module was loaded with (fuel budget and host bindings).
     *
     * @return the module options
     */
    public WasmModuleOptions options() {
        return options;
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

    /**
     * Runs a native operation while tracking that this handle is active on the current
     * thread, rejecting re-entrant use (which would deadlock the native instance lock).
     */
    private <T> T guarded(long currentHandle, String operation, Supplier<T> action) {
        Set<Long> active = ACTIVE_HANDLES.get();
        if (!active.add(currentHandle)) {
            throw new IllegalStateException("Re-entrant " + operation + " on WasmModule handle "
                    + currentHandle + " is not supported (the module is already executing on this thread,"
                    + " for example inside one of its own host functions)");
        }
        try {
            return action.get();
        } finally {
            active.remove(currentHandle);
            if (active.isEmpty()) {
                ACTIVE_HANDLES.remove();
            }
        }
    }

    @Override
    public String toString() {
        long current = handle.get();
        return "WasmModule[path=" + wasmPath + ", "
                + (current == CLOSED ? "closed" : "handle=" + current) + "]";
    }
}
