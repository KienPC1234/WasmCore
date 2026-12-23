package dev.wasmcore.internal;

import java.nio.ByteBuffer;

/**
 * Raw JNI surface implemented by the Rust crate in {@code rust-runtime/}.
 *
 * <p><strong>Internal API.</strong> Use {@link dev.wasmcore.WasmCore},
 * {@link dev.wasmcore.CompiledModule}, {@link dev.wasmcore.WasmModule},
 * {@link dev.wasmcore.WasmModuleOptions} and the public callback interfaces instead of
 * calling these methods directly.
 *
 * <p>Every method returns a neutral value ({@code 0}, {@code false}, {@code null} or
 * nothing) and leaves a pending typed {@code dev.wasmcore.WasmExecutionException}
 * subclass in the JVM when something goes wrong; the Rust side never panics across the
 * JNI boundary. The method names below must match the exported symbols in
 * {@code rust-runtime/src/lib.rs}
 * ({@code Java_dev_wasmcore_internal_NativeBindings_<method>}). None of the methods are
 * overloaded, so the JNI names need no signature mangling.
 */
public final class NativeBindings {

    private NativeBindings() {
    }

    /**
     * Compiles and instantiates a module with the given limits and host callbacks,
     * returning its handle ({@code 0} on failure).
     *
     * @param wasmBytes        the WebAssembly binary (or WAT text)
     * @param fuelLimit        per-call fuel budget, or zero for unlimited fuel
     * @param timeoutMillis    per-call wall-clock timeout in milliseconds ({@code 0} = none)
     * @param memoryLimitBytes linear-memory limit in bytes
     * @param maxModuleBytes   maximum accepted module size in bytes
     * @param hostModules      import module names, parallel to the other host arrays
     * @param hostNames        import function names
     * @param hostKinds        callback signature codes (see {@code HostBindings})
     * @param hostCallbacks    Java callback objects
     * @return a positive handle, or {@code 0} if an exception was thrown
     */
    public static native long load(
            byte[] wasmBytes,
            long fuelLimit,
            long timeoutMillis,
            long memoryLimitBytes,
            long maxModuleBytes,
            String[] hostModules,
            String[] hostNames,
            int[] hostKinds,
            Object[] hostCallbacks,
            String[] hostParamSigs,
            String[] hostResultSigs,
            boolean wasiEnabled,
            String[] wasiArgs,
            String[] wasiEnvKeys,
            String[] wasiEnvValues,
            boolean wasiCaptureOutput,
            int wasiMaxOutputBytes,
            boolean wasiAllowClock,
            boolean wasiAllowRandom,
            Object wasiOnStdout,
            Object wasiOnStderr,
            String cacheDir,
            boolean debugInfo);

    /**
     * Compiles {@code wasmBytes} and atomically swaps it into the slot behind
     * {@code handle}, re-applying the limits and host callbacks. The old instance is
     * dropped after the swap. In-flight calls on the handle are allowed to finish first.
     *
     * @param handle           an existing module handle
     * @param wasmBytes        the replacement WebAssembly binary (or WAT text)
     * @param fuelLimit        per-call fuel budget, or zero for unlimited fuel
     * @param timeoutMillis    per-call wall-clock timeout in milliseconds ({@code 0} = none)
     * @param memoryLimitBytes linear-memory limit in bytes
     * @param maxModuleBytes   maximum accepted module size in bytes
     * @param hostModules      import module names
     * @param hostNames        import function names
     * @param hostKinds        callback signature codes
     * @param hostCallbacks    Java callback objects
     * @return {@code true} if the instance was swapped, {@code false} if the handle is
     *         not loaded; {@code false} with a pending exception if compilation failed
     */
    public static native boolean reload(
            long handle,
            byte[] wasmBytes,
            long fuelLimit,
            long timeoutMillis,
            long memoryLimitBytes,
            long maxModuleBytes,
            String[] hostModules,
            String[] hostNames,
            int[] hostKinds,
            Object[] hostCallbacks,
            String[] hostParamSigs,
            String[] hostResultSigs,
            boolean wasiEnabled,
            String[] wasiArgs,
            String[] wasiEnvKeys,
            String[] wasiEnvValues,
            boolean wasiCaptureOutput,
            int wasiMaxOutputBytes,
            boolean wasiAllowClock,
            boolean wasiAllowRandom,
            Object wasiOnStdout,
            Object wasiOnStderr,
            String cacheDir,
            boolean debugInfo);

    /**
     * Compiles a module without instantiating it and returns a compiled-module handle
     * ({@code 0} on failure).
     *
     * @param wasmBytes      the WebAssembly binary (or WAT text)
     * @param maxModuleBytes maximum accepted module size in bytes
     * @param cacheDir       optional disk AOT cache directory (nullable)
     * @param debugInfo      whether to compile with debug info and detailed backtraces
     * @return a positive compiled-module handle, or {@code 0} if an exception was thrown
     */
    public static native long compile(byte[] wasmBytes, long maxModuleBytes, String cacheDir, boolean debugInfo);

    /** Compiles the engine variant for the supplied fuel mode (zero for unlimited fuel). */
    public static native long compileWithFuel(
            byte[] wasmBytes, long maxModuleBytes, String cacheDir, boolean debugInfo, long fuelLimit);

    /**
     * Instantiates a fresh, independent module from a compiled-module handle.
     *
     * @param compiledHandle   handle returned by {@link #compile(byte[], long, String, boolean)}
     * @param fuelLimit        per-call fuel budget, or zero for unlimited fuel
     * @param timeoutMillis    per-call wall-clock timeout in milliseconds ({@code 0} = none)
     * @param memoryLimitBytes linear-memory limit in bytes
     * @param hostModules      import module names
     * @param hostNames        import function names
     * @param hostKinds        callback signature codes
     * @param hostCallbacks    Java callback objects
     * @return a positive module handle, or {@code 0} if an exception was thrown
     */
    public static native long instantiateCompiled(
            long compiledHandle,
            long fuelLimit,
            long timeoutMillis,
            long memoryLimitBytes,
            String[] hostModules,
            String[] hostNames,
            int[] hostKinds,
            Object[] hostCallbacks,
            String[] hostParamSigs,
            String[] hostResultSigs,
            boolean wasiEnabled,
            String[] wasiArgs,
            String[] wasiEnvKeys,
            String[] wasiEnvValues,
            boolean wasiCaptureOutput,
            int wasiMaxOutputBytes,
            boolean wasiAllowClock,
            boolean wasiAllowRandom,
            Object wasiOnStdout,
            Object wasiOnStderr,
            boolean debugInfo);

    /**
     * Returns the fuel consumed by the most recent guest call on {@code handle}.
     *
     * @param handle the module handle
     * @return consumed fuel units ({@code 0} before the first call)
     */
    public static native long lastConsumedFuel(long handle);

    /**
     * Drains and returns captured WASI stdout bytes for {@code handle}.
     *
     * @param handle the module handle
     * @return captured bytes (empty if WASI or capture is disabled)
     */
    public static native byte[] drainStdout(long handle);

    /**
     * Drains and returns captured WASI stderr bytes for {@code handle}.
     *
     * @param handle the module handle
     * @return captured bytes (empty if WASI or capture is disabled)
     */
    public static native byte[] drainStderr(long handle);

    /**
     * Releases a compiled-module handle. Instances already created from it keep working.
     *
     * @param compiledHandle handle returned by {@link #compile(byte[], long, String, boolean)}
     */
    public static native void releaseCompiled(long compiledHandle);

    /**
     * Removes the module behind {@code handle} from the handle table and drops it.
     * Unknown handles are ignored.
     *
     * @param handle the handle to unload
     */
    public static native void unload(long handle);

    /**
     * Requests cancellation of the call currently running on {@code handle}. The epoch
     * callback notices the flag within roughly 10 ms and the call fails with a
     * {@code WasmCancelledException}. The flag is cleared at the start of the next call.
     *
     * @param handle the module handle
     * @return {@code true} if the handle is loaded and the request was recorded
     */
    public static native boolean cancel(long handle);

    /**
     * Calls an exported {@code () -> ()} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     */
    public static native void callVoid(long handle, String funcName);

    /**
     * Calls an exported {@code () -> i32} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @return the function result, or {@code 0} if an exception was thrown
     */
    public static native int callInt0(long handle, String funcName);

    /**
     * Calls an exported {@code (i32) -> i32} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param a        the {@code i32} argument
     * @return the function result, or {@code 0} if an exception was thrown
     */
    public static native int callInt1(long handle, String funcName, int a);

    /**
     * Calls an exported {@code (i32, i32) -> i32} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param a        first argument
     * @param b        second argument
     * @return the function result, or {@code 0} if an exception was thrown
     */
    public static native int callInt(long handle, String funcName, int a, int b);

    /**
     * Calls an exported {@code () -> i64} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @return the function result, or {@code 0} if an exception was thrown
     */
    public static native long callLong0(long handle, String funcName);

    /**
     * Calls an exported {@code (i64) -> i64} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param a        the {@code i64} argument
     * @return the function result, or {@code 0} if an exception was thrown
     */
    public static native long callLong1(long handle, String funcName, long a);

    /**
     * Calls an exported {@code (i64, i64) -> i64} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param a        first argument
     * @param b        second argument
     * @return the function result, or {@code 0} if an exception was thrown
     */
    public static native long callLong(long handle, String funcName, long a, long b);

    /**
     * Calls an exported {@code () -> f64} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @return the function result, or {@code 0.0} if an exception was thrown
     */
    public static native double callDouble0(long handle, String funcName);

    /**
     * Calls an exported {@code (f64) -> f64} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param a        the {@code f64} argument
     * @return the function result, or {@code 0.0} if an exception was thrown
     */
    public static native double callDouble1(long handle, String funcName, double a);

    /**
     * Calls an exported {@code (f64, f64) -> f64} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param a        first argument
     * @param b        second argument
     * @return the function result, or {@code 0.0} if an exception was thrown
     */
    public static native double callDouble(long handle, String funcName, double a, double b);

    public static native long resolveFunction(long handle, String funcName);

    public static native void callVoidById(long handle, long id);

    public static native int callInt0ById(long handle, long id);

    public static native int callInt1ById(long handle, long id, int a);

    public static native int callIntById(long handle, long id, int a, int b);

    public static native long callLong0ById(long handle, long id);

    public static native long callLong1ById(long handle, long id, long a);

    public static native long callLongById(long handle, long id, long a, long b);

    public static native double callDouble0ById(long handle, long id);

    public static native double callDouble1ById(long handle, long id, double a);

    public static native double callDoubleById(long handle, long id, double a, double b);

    public static native byte[] callBytesById(long handle, long id, byte[] input);

    public static native int callBytesDirectById(
            long handle, long id, ByteBuffer input, int inputOffset, int inputLength,
            ByteBuffer output, int outputOffset, int outputLength);

    /**
     * Dynamically calls an exported function with any combination of {@code i32},
     * {@code i64}, {@code f32} and {@code f64} parameters and results (including
     * multi-value results).
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param args     boxed arguments ({@code Integer}, {@code Long}, {@code Float}, {@code Double})
     * @return the boxed results in declaration order (empty for void functions), or
     *         {@code null} if an exception was thrown
     */
    public static native Object[] callGeneric(long handle, String funcName, Object[] args);

    /**
     * Reports whether the module exports a function or other item with this name.
     *
     * @param handle the module handle
     * @param name   the export name to look for
     * @return {@code true} if the export exists; {@code false} otherwise (or on error)
     */
    public static native boolean hasExport(long handle, String name);

    /**
     * Describes every export of the module.
     *
     * @param handle the module handle
     * @return encoded export descriptions, or {@code null} if an exception was thrown
     */
    public static native String[] exports(long handle);

    /**
     * Describes every import of the module.
     *
     * @param handle the module handle
     * @return encoded import descriptions, or {@code null} if an exception was thrown
     */
    public static native String[] imports(long handle);

    /**
     * Copies bytes out of the module's exported linear memory ({@code memory}).
     *
     * @param handle the module handle
     * @param offset wasm pointer (unsigned 32-bit address) to start reading at
     * @param length number of bytes to read
     * @return a new array with the bytes, or {@code null} if an exception was thrown
     */
    public static native byte[] readMemory(long handle, int offset, int length);

    /**
     * Copies bytes into the module's exported linear memory ({@code memory}).
     *
     * @param handle the module handle
     * @param offset wasm pointer (unsigned 32-bit address) to start writing at
     * @param data   bytes to write
     */
    public static native void writeMemory(long handle, int offset, byte[] data);

    /**
     * Returns the current size of the module's exported linear memory in bytes.
     *
     * @param handle the module handle
     * @return the size in bytes, or {@code 0} if an exception was thrown
     */
    public static native long memorySize(long handle);

    /**
     * Calls the guest's {@code wasmcore_alloc(size) -> ptr} allocator.
     *
     * @param handle the module handle
     * @param size   number of bytes to reserve (must not be negative)
     * @return the wasm pointer returned by the guest allocator, or {@code 0} if an
     *         exception was thrown
     */
    public static native int allocate(long handle, int size);

    /**
     * Calls an exported byte-buffer function {@code (i32, i32) -> i64} using the
     * {@code memory} / {@code wasmcore_alloc} / packed-descriptor ABI.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param input    bytes copied into guest memory
     * @return a new array with the output bytes, or {@code null} if an exception was thrown
     */
    public static native byte[] callBytes(long handle, String funcName, byte[] input);

    /**
     * Same guest ABI as {@link #callBytes(long, String, byte[])}, but reads the input
     * from and writes the output directly into Java direct {@link ByteBuffer}s.
     *
     * @param handle       the module handle
     * @param funcName     the exported function name
     * @param input        direct input buffer
     * @param inputOffset  byte offset into {@code input}
     * @param inputLength  number of input bytes to read
     * @param output       direct, writable output buffer
     * @param outputOffset byte offset into {@code output}
     * @param outputLength number of bytes available for the output
     * @return the number of bytes written to {@code output}, or {@code 0} on error
     */
    public static native int callBytesDirect(
            long handle,
            String funcName,
            ByteBuffer input,
            int inputOffset,
            int inputLength,
            ByteBuffer output,
            int outputOffset,
            int outputLength);

    /**
     * Reads bytes from the linear memory of the guest call currently suspended in a
     * memory-aware host callback on this thread (used by {@code WasmHostContext}).
     *
     * @param offset wasm pointer to start reading at
     * @param length number of bytes to read
     * @return a new array with the bytes, or {@code null} if an exception was thrown
     */
    public static native byte[] hostReadMemory(int offset, int length);

    /**
     * Writes bytes into the linear memory of the guest call currently suspended in a
     * memory-aware host callback on this thread (used by {@code WasmHostContext}).
     *
     * @param offset wasm pointer to start writing at
     * @param data   bytes to write
     */
    public static native void hostWriteMemory(int offset, byte[] data);

    /**
     * Returns the linear-memory size of the guest call currently suspended in a
     * memory-aware host callback on this thread (used by {@code WasmHostContext}).
     *
     * @return memory size in bytes, or {@code 0} if an exception was thrown
     */
    public static native long hostMemorySize();

    /**
     * Returns the embedded Wasmtime crate version string compiled into the native runtime.
     *
     * @return Wasmtime version string, or {@code null} on error
     */
    public static native String wasmtimeVersion();
}
