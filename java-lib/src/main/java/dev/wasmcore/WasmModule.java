package dev.wasmcore;

import dev.wasmcore.internal.HostBindings;
import dev.wasmcore.internal.NativeBindings;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;
import java.util.Optional;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Function;
import java.util.function.Supplier;

/**
 * A loaded WebAssembly module backed by a native WasmCore handle.
 *
 * <p>Instances are created by {@link WasmCore#loadModule(Path)},
 * {@link WasmCore#loadModule(byte[])}, {@link WasmCore#loadModule(Path, WasmModuleOptions)},
 * {@link WasmCore#loadModule(byte[], WasmModuleOptions)} or
 * {@link CompiledModule#newInstance(WasmModuleOptions)} and own a native resource, so they
 * must be closed (preferably with try-with-resources):
 * <pre>{@code
 * try (WasmModule module = WasmCore.loadModule(path)) {
 *     module.callInt("add", 10, 32);
 *     module.hotReload(); // picks up a new binary from the same path
 * }
 * }</pre>
 *
 * <h2>Thread safety</h2>
 * <p>A module may be shared between threads. Calls on the same module are serialized
 * by the native per-instance lock; calls on different modules (including different
 * instances created from the same {@link CompiledModule}) run concurrently.
 * {@link #hotReload()} and {@link #close()} wait for in-flight calls on the same
 * module to finish. Closing a module while another thread is calling it is safe but
 * racy by nature: the in-flight call may complete or fail with a
 * {@link WasmExecutionException} for the now-unknown handle. {@link #cancel()} is
 * thread-safe and does not wait for the call.
 *
 * <h2>Limits, timeouts and typed failures</h2>
 * <p>Every call receives a fresh fuel budget when enabled ({@link WasmModuleOptions#fuelLimit()}),
 * wall-clock deadline ({@link WasmModuleOptions#timeoutMillis()}) and shares the
 * module's linear-memory limit ({@link WasmModuleOptions#memoryLimitBytes()}).
 * Failures are reported as specific {@link WasmExecutionException} subclasses:
 * <ul>
 *   <li>{@link WasmFuelExhaustedException} – fuel budget exhausted,</li>
 *   <li>{@link WasmTimeoutException} – wall-clock timeout elapsed,</li>
 *   <li>{@link WasmCancelledException} – cancelled via {@link #cancel()},</li>
 *   <li>{@link WasmHostException} – a Java host callback threw,</li>
 *   <li>{@link WasmTrapException} – any other guest trap (see
 *       {@link WasmTrapException#kind()}).</li>
 * </ul>
 * A failed call never corrupts the module: it remains usable and the next call starts
 * with a fresh budget and deadline.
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
    private static final ThreadLocal<ActiveHandles> ACTIVE_HANDLES =
            ThreadLocal.withInitial(ActiveHandles::new);

    private static final class ActiveHandles {
        private long[] handles = new long[4];
        private int depth;

        boolean contains(long handle) {
            for (int index = 0; index < depth; index++) {
                if (handles[index] == handle) {
                    return true;
                }
            }
            return false;
        }

        void push(long handle) {
            if (depth == handles.length) {
                handles = Arrays.copyOf(handles, depth * 2);
            }
            handles[depth++] = handle;
        }

        void pop() {
            depth--;
        }
    }

    /** File this module was loaded from and reloads from, or {@code null} for in-memory modules. */
    private final Path wasmPath;
    private final WasmModuleOptions options;
    private final HostBindings hostBindings;
    private final AtomicLong handle;

    WasmModule(Path wasmPath, long handle, WasmModuleOptions options, HostBindings hostBindings) {
        this.wasmPath = wasmPath == null ? null : wasmPath.toAbsolutePath().normalize();
        this.options = Objects.requireNonNull(options, "options");
        this.hostBindings = Objects.requireNonNull(hostBindings, "hostBindings");
        if (handle == CLOSED) {
            throw new IllegalArgumentException("handle must not be 0");
        }
        this.handle = new AtomicLong(handle);
    }

    // ------------------------------------------------------------------
    // Function calls
    // ------------------------------------------------------------------

    /**
     * Calls an exported function with signature {@code () -> ()}.
     *
     * @param funcName name of the exported function
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, a host function fails, or the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public void callVoid(String funcName) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callVoid");
        try {
            NativeBindings.callVoid(current, funcName);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code () -> i32}.
     *
     * @param funcName name of the exported function
     * @return the {@code i32} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public int callInt(String funcName) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callInt");
        try {
            return NativeBindings.callInt0(current, funcName);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code (i32) -> i32}.
     *
     * @param funcName name of the exported function
     * @param a        the {@code i32} argument
     * @return the {@code i32} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public int callInt(String funcName, int a) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callInt");
        try {
            return NativeBindings.callInt1(current, funcName, a);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code (i32, i32) -> i32}.
     *
     * @param funcName name of the exported function
     * @param a        first {@code i32} argument
     * @param b        second {@code i32} argument
     * @return the {@code i32} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public int callInt(String funcName, int a, int b) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callInt");
        try {
            return NativeBindings.callInt(current, funcName, a, b);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code () -> i64}.
     *
     * @param funcName name of the exported function
     * @return the {@code i64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public long callLong(String funcName) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callLong");
        try {
            return NativeBindings.callLong0(current, funcName);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code (i64) -> i64}.
     *
     * @param funcName name of the exported function
     * @param a        the {@code i64} argument
     * @return the {@code i64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public long callLong(String funcName, long a) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callLong");
        try {
            return NativeBindings.callLong1(current, funcName, a);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code (i64, i64) -> i64}.
     *
     * @param funcName name of the exported function
     * @param a        first {@code i64} argument
     * @param b        second {@code i64} argument
     * @return the {@code i64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public long callLong(String funcName, long a, long b) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callLong");
        try {
            return NativeBindings.callLong(current, funcName, a, b);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code () -> f64}.
     *
     * @param funcName name of the exported function
     * @return the {@code f64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public double callDouble(String funcName) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callDouble");
        try {
            return NativeBindings.callDouble0(current, funcName);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code (f64) -> f64}.
     *
     * @param funcName name of the exported function
     * @param a        the {@code f64} argument
     * @return the {@code f64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public double callDouble(String funcName, double a) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callDouble");
        try {
            return NativeBindings.callDouble1(current, funcName, a);
        } finally {
            exitCall();
        }
    }

    /**
     * Calls an exported function with signature {@code (f64, f64) -> f64}.
     *
     * @param funcName name of the exported function
     * @param a        first {@code f64} argument
     * @param b        second {@code f64} argument
     * @return the {@code f64} result
     * @throws WasmExecutionException if the export is missing, has a different signature,
     *                                traps, runs out of fuel/time, a host function fails, or
     *                                the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code funcName} is {@code null}
     */
    public double callDouble(String funcName, double a, double b) {
        Objects.requireNonNull(funcName, "funcName");
        long current = enterCall("callDouble");
        try {
            return NativeBindings.callDouble(current, funcName, a, b);
        } finally {
            exitCall();
        }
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
     * Dynamically calls an exported function with any combination of {@code i32},
     * {@code i64}, {@code f32} and {@code f64} arguments and results, including
     * multi-value results.
     *
     * <p>Arguments are boxed as {@link Integer} (i32), {@link Long} (i64), {@link Float}
     * (f32) or {@link Double} (f64); results are returned boxed in the same set of types,
     * in declaration order. Void functions return an empty array. The call is checked
     * against the export's signature before execution, so wrong argument counts or types
     * produce a descriptive {@link WasmExecutionException}. The same fuel budget, timeout,
     * cancellation and trap classification as the typed call methods apply.
     *
     * @param funcName name of the exported function
     * @param args     boxed arguments matching the export's parameter types
     * @return the boxed results (empty for {@code () -> ()})
     * @throws IllegalArgumentException if an argument is {@code null} or not {@code Integer},
     *                                  {@code Long}, {@code Float} or {@code Double}
     * @throws WasmExecutionException   if the export is missing, the argument count or types
     *                                  do not match its signature, it uses unsupported value
     *                                  types, it traps/runs out of fuel or time, a host
     *                                  function fails, or the handle is no longer loaded
     * @throws IllegalStateException    if this module has been closed or is already
     *                                  executing on the calling thread
     * @throws NullPointerException     if {@code funcName} or {@code args} is {@code null}
     */
    public Object[] call(String funcName, Object... args) {
        Objects.requireNonNull(funcName, "funcName");
        Objects.requireNonNull(args, "args");
        for (int i = 0; i < args.length; i++) {
            Object arg = args[i];
            if (!(arg instanceof Integer || arg instanceof Long || arg instanceof Float || arg instanceof Double)) {
                throw new IllegalArgumentException("argument " + i + " has unsupported type "
                        + (arg == null ? "null" : arg.getClass().getName())
                        + " (expected Integer, Long, Float or Double)");
            }
        }
        long current = requireOpenHandle();
        return guarded(current, "call", () -> NativeBindings.callGeneric(current, funcName, args));
    }

    /**
     * Describes every export of the current instance: functions with their full
     * signatures, linear memory, tables and globals. Reflects hot reloads.
     *
     * @return immutable list of exports sorted by name
     * @throws WasmExecutionException if the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     */
    public List<WasmExport> exports() {
        long current = requireOpenHandle();
        String[] encoded = guarded(current, "exports", () -> NativeBindings.exports(current));
        return decodeList(encoded, WasmExport::parse);
    }

    /**
     * Describes every import of the current instance (module, name, kind and type).
     * Reflects hot reloads.
     *
     * @return immutable list of imports sorted by module and name
     * @throws WasmExecutionException if the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     */
    public List<WasmImport> imports() {
        long current = requireOpenHandle();
        String[] encoded = guarded(current, "imports", () -> NativeBindings.imports(current));
        return decodeList(encoded, WasmImport::parse);
    }

    private static <T> List<T> decodeList(String[] encoded, Function<String, T> parser) {
        if (encoded == null) {
            return List.of();
        }
        List<T> result = new ArrayList<>(encoded.length);
        for (String line : encoded) {
            result.add(parser.apply(line));
        }
        return List.copyOf(result);
    }

    // ------------------------------------------------------------------
    // Linear memory helpers
    // ------------------------------------------------------------------

    /**
     * Copies bytes out of the module's exported linear memory ({@code memory}).
     *
     * @param offset wasm pointer (unsigned 32-bit address) to start reading at; values
     *               above 2 GiB may appear negative as Java {@code int}s
     * @param length number of bytes to read (must not be negative)
     * @return a new array with the bytes
     * @throws WasmExecutionException if the module has no exported {@code memory}, the range
     *                                is out of bounds, or the handle is no longer loaded
     * @throws IllegalArgumentException if {@code length} is negative
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     */
    public byte[] readMemory(int offset, int length) {
        if (length < 0) {
            throw new IllegalArgumentException("length must not be negative, got " + length);
        }
        long current = requireOpenHandle();
        return guarded(current, "readMemory", () -> NativeBindings.readMemory(current, offset, length));
    }

    /**
     * Copies bytes into the module's exported linear memory ({@code memory}).
     *
     * @param offset wasm pointer (unsigned 32-bit address) to start writing at
     * @param data   bytes to write
     * @throws WasmExecutionException if the module has no exported {@code memory}, the range
     *                                is out of bounds, or the handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if {@code data} is {@code null}
     */
    public void writeMemory(int offset, byte[] data) {
        Objects.requireNonNull(data, "data");
        long current = requireOpenHandle();
        guarded(current, "writeMemory", () -> {
            NativeBindings.writeMemory(current, offset, data);
            return null;
        });
    }

    /**
     * Returns the current size of the module's exported linear memory in bytes.
     *
     * @return memory size in bytes (multiple of the 64 KiB wasm page size)
     * @throws WasmExecutionException if the module has no exported {@code memory} or the
     *                                handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     */
    public long memorySizeBytes() {
        long current = requireOpenHandle();
        return guarded(current, "memorySizeBytes", () -> NativeBindings.memorySize(current));
    }

    /**
     * Returns the current size of the module's exported linear memory in 64 KiB
     * WebAssembly pages. Reflects {@code memory.grow} and {@link #hotReload()}.
     *
     * @return memory size in 64 KiB pages
     * @throws WasmExecutionException if the module has no exported {@code memory} or the
     *                                handle is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     */
    public long memoryPages() {
        return memorySizeBytes() / 65_536L;
    }

    /**
     * Calls the guest's {@code wasmcore_alloc(size) -> ptr} allocator and returns the wasm
     * pointer to a writable region of {@code size} bytes.
     *
     * <p>Combine with {@link #writeMemory(int, byte[])} / {@link #readMemory(int, int)} to
     * implement custom ABIs (for example passing strings or structs to the guest). The
     * allocator call itself consumes fuel/time like any other guest call.
     *
     * @param size number of bytes to reserve (must not be negative)
     * @return the wasm pointer returned by the guest allocator
     * @throws WasmExecutionException if the module has no {@code wasmcore_alloc} export, the
     *                                allocator traps or runs out of fuel/time, or the handle
     *                                is no longer loaded
     * @throws IllegalArgumentException if {@code size} is negative
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     */
    public int allocate(int size) {
        if (size < 0) {
            throw new IllegalArgumentException("size must not be negative, got " + size);
        }
        long current = requireOpenHandle();
        return guarded(current, "allocate", () -> NativeBindings.allocate(current, size));
    }

    // ------------------------------------------------------------------
    // Byte-buffer calls
    // ------------------------------------------------------------------

    /**
     * Resolves a function in the current instance for repeated typed calls.
     * Resolve it again after a successful hot reload.
     *
     * @throws WasmExecutionException if the export is missing or has no supported signature
     * @throws IllegalStateException if the module is closed or already executing on this thread
     */
    public WasmFunction resolveFunction(String name) {
        Objects.requireNonNull(name, "name");
        long current = enterCall("resolveFunction");
        try {
            return new WasmFunction(this, NativeBindings.resolveFunction(current, name));
        } finally {
            exitCall();
        }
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
     *                                function traps, runs out of fuel/time, a host function
     *                                fails, returns an out-of-bounds buffer, or the handle
     *                                is no longer loaded
     * @throws IllegalStateException  if this module has been closed or is already
     *                                executing on the calling thread
     * @throws NullPointerException   if any argument is {@code null}
     */
    public byte[] callBytes(String funcName, byte[] input) {
        Objects.requireNonNull(funcName, "funcName");
        Objects.requireNonNull(input, "input");
        long current = enterCall("callBytes");
        try {
            return NativeBindings.callBytes(current, funcName, input);
        } finally {
            exitCall();
        }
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
     *   <li>Input and output regions can overlap. Input is copied into guest memory
     *       before the output is written.</li>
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
        validateDirectBuffers(input, output);

        long current = enterCall("callBytes");
        try {
            int outputOffset = output.position();
            int written = NativeBindings.callBytesDirect(
                    current, funcName, input, input.position(), input.remaining(), output, outputOffset, output.remaining());
            output.position(outputOffset + written);
            return written;
        } finally {
            exitCall();
        }
    }

    static void validateDirectBuffers(ByteBuffer input, ByteBuffer output) {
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
    }

    // ------------------------------------------------------------------
    // Hot reload and lifecycle
    // ------------------------------------------------------------------

    /**
     * Re-reads the module file from disk and atomically swaps the running instance
     * behind this module's handle, re-applying this module's {@link WasmModuleOptions}
     * (limits, timeout, memory limit, size limit and host-function bindings).
     *
     * <p>This module object and its handle stay the same; only the guest code, memory
     * and globals are replaced. The new binary is compiled before the existing instance
     * is touched, and in-flight calls on this module are allowed to finish on the old
     * instance first. If compilation or instantiation fails a {@link WasmLoadException}
     * is thrown and the previously loaded instance keeps running unchanged.
     *
     * <p>Only modules loaded from a file can use this method; for modules created from
     * memory ({@link WasmCore#loadModule(byte[])}, {@link CompiledModule}) use
     * {@link #hotReload(byte[])}.
     *
     * @return {@code true} if the instance was swapped; {@code false} if the native
     *         handle was no longer loaded (for example it was unloaded elsewhere)
     * @throws WasmLoadException     if the file cannot be read or the new bytes are not a
     *                               valid instantiable WebAssembly module
     * @throws IllegalStateException if this module has been closed, is already executing on
     *                               the calling thread, or was not loaded from a file
     */
    public boolean hotReload() {
        long current = requireOpenHandle();
        if (wasmPath == null) {
            throw new IllegalStateException("WasmModule was not loaded from a file (" + sourceLabel()
                    + "); use hotReload(byte[] wasmBytes) or load from a Path to use hotReload()");
        }
        return reloadFromBytes(current, WasmCore.readModuleBytes(wasmPath));
    }

    /**
     * Atomically swaps the running instance behind this module's handle with a new
     * binary supplied in memory, re-applying this module's {@link WasmModuleOptions}.
     *
     * <p>Works for file-backed and in-memory modules. The byte array is not retained.
     * Semantics are otherwise identical to {@link #hotReload()}: in-flight calls finish
     * on the old instance, compilation happens before the swap, and a failed load leaves
     * the old instance untouched.
     *
     * @param wasmBytes the replacement WebAssembly binary (or WAT text)
     * @return {@code true} if the instance was swapped; {@code false} if the native
     *         handle was no longer loaded
     * @throws WasmLoadException     if the bytes are too large or are not a valid
     *                               instantiable WebAssembly module
     * @throws IllegalStateException if this module has been closed or is already executing
     *                               on the calling thread
     * @throws NullPointerException  if {@code wasmBytes} is {@code null}
     */
    public boolean hotReload(byte[] wasmBytes) {
        Objects.requireNonNull(wasmBytes, "wasmBytes");
        long current = requireOpenHandle();
        return reloadFromBytes(current, wasmBytes);
    }

    private boolean reloadFromBytes(long current, byte[] wasmBytes) {
        WasiOptions wasi = options.wasiOptions().orElse(null);
        String[] empty = new String[0];
        String[] wasiArgs = wasi == null ? empty : wasi.args().toArray(String[]::new);
        String[] wasiEnvKeys = wasi == null ? empty : wasi.env().keySet().toArray(String[]::new);
        String[] wasiEnvValues = wasi == null ? empty : wasi.env().values().toArray(String[]::new);
        return guarded(current, "hotReload", () -> NativeBindings.reload(
                current,
                wasmBytes,
                options.fuelLimit(),
                options.timeoutMillis(),
                options.memoryLimitBytes(),
                options.maxModuleBytes(),
                hostBindings.modules(),
                hostBindings.names(),
                hostBindings.kinds(),
                hostBindings.callbacks(),
                hostBindings.paramSignatures(),
                hostBindings.resultSignatures(),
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
                options.debugInfo()));
    }

    /**
     * Returns the fuel consumed by the most recent guest call on this module, or
     * {@code 0} before the first call or when fuel metering is disabled.
     *
     * @return fuel units consumed by the last call
     * @throws IllegalStateException if this module has been closed or is executing on this thread
     */
    public long lastConsumedFuel() {
        long current = requireOpenHandle();
        return guarded(current, "lastConsumedFuel", () -> NativeBindings.lastConsumedFuel(current));
    }

    /**
     * Drains and returns bytes written to WASI stdout ({@code fd 1}) since the last drain.
     *
     * <p>Returns an empty array if WASI is disabled or {@link WasiOptions#captureOutput()}
     * is {@code false}.
     *
     * @return captured stdout bytes
     * @throws IllegalStateException if this module has been closed or is executing on this thread
     */
    public byte[] drainStdout() {
        long current = requireOpenHandle();
        return guarded(current, "drainStdout", () -> NativeBindings.drainStdout(current));
    }

    /**
     * Drains and returns bytes written to WASI stderr ({@code fd 2}) since the last drain.
     *
     * <p>Returns an empty array if WASI is disabled or {@link WasiOptions#captureOutput()}
     * is {@code false}.
     *
     * @return captured stderr bytes
     * @throws IllegalStateException if this module has been closed or is executing on this thread
     */
    public byte[] drainStderr() {
        long current = requireOpenHandle();
        return guarded(current, "drainStderr", () -> NativeBindings.drainStderr(current));
    }

    /**
     * Convenience wrapper around {@link #drainStdout()} decoded as UTF-8.
     *
     * @return captured stdout text
     */
    public String drainStdoutUtf8() {
        return new String(drainStdout(), StandardCharsets.UTF_8);
    }

    /**
     * Convenience wrapper around {@link #drainStderr()} decoded as UTF-8.
     *
     * @return captured stderr text
     */
    public String drainStderrUtf8() {
        return new String(drainStderr(), StandardCharsets.UTF_8);
    }

    /**
     * Requests cancellation of the call currently running on this module, if any.
     *
     * <p>This method is thread-safe and non-blocking: call it from another thread while a
     * call is in progress. The running call is interrupted by the epoch callback within
     * roughly 10 ms and fails with {@link WasmCancelledException}. Cancellation is only
     * noticed while guest code is executing, not while a Java host function is running.
     *
     * <p>A request made while no call is running is harmless: the flag is cleared at the
     * start of the next call. Cancelling the module from inside one of its own host
     * functions is allowed and cancels that call once the callback returns to the guest.
     * The module stays usable after a cancelled call.
     *
     * @throws IllegalStateException  if this module has been closed
     * @throws WasmExecutionException if the native handle was unloaded concurrently
     */
    public void cancel() {
        long current = requireOpenHandle();
        if (!NativeBindings.cancel(current)) {
            throw new WasmExecutionException("unknown or already unloaded module handle: " + current);
        }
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
     * Returns the options this module was loaded with (fuel budget, timeout, memory
     * limit, maximum module size and host bindings).
     *
     * @return the module options
     */
    public WasmModuleOptions options() {
        return options;
    }

    /**
     * Returns the absolute path this module was loaded from and reloads from, or an empty
     * {@link Optional} when the module was loaded from memory ({@code byte[]} or a
     * {@link CompiledModule}).
     *
     * @return the module file path, if the module is file-backed
     */
    public Optional<Path> path() {
        return Optional.ofNullable(wasmPath);
    }

    private String sourceLabel() {
        return wasmPath != null ? wasmPath.toString() : "<in-memory module>";
    }

    private long requireOpenHandle() {
        long current = handle.get();
        if (current == CLOSED) {
            throw new IllegalStateException("WasmModule is closed: " + sourceLabel());
        }
        return current;
    }

    /**
     * Runs a native operation while tracking that this handle is active on the current
     * thread, rejecting re-entrant use (which would deadlock the native instance lock).
     */
    private <T> T guarded(long currentHandle, String operation, Supplier<T> action) {
        ActiveHandles active = ACTIVE_HANDLES.get();
        enterOperation(active, currentHandle, operation);
        try {
            return action.get();
        } finally {
            active.pop();
        }
    }

    private static void enterOperation(ActiveHandles active, long currentHandle, String operation) {
        if (active.contains(currentHandle)) {
            throw new IllegalStateException("Re-entrant " + operation + " on WasmModule handle "
                    + currentHandle + " is not supported (the module is already executing on this thread,"
                    + " for example inside one of its own host functions)");
        }
        active.push(currentHandle);
    }

    long enterCall(String operation) {
        long current = requireOpenHandle();
        enterOperation(ACTIVE_HANDLES.get(), current, operation);
        return current;
    }

    static void exitCall() {
        ACTIVE_HANDLES.get().pop();
    }

    @Override
    public String toString() {
        long current = handle.get();
        return "WasmModule[source=" + sourceLabel() + ", "
                + (current == CLOSED ? "closed" : "handle=" + current) + "]";
    }
}
