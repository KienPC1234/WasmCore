package dev.wasmcore.internal;

import java.nio.ByteBuffer;

/**
 * Raw JNI surface implemented by the Rust crate in {@code rust-runtime/}.
 *
 * <p><strong>Internal API.</strong> Use {@link dev.wasmcore.WasmCore},
 * {@link dev.wasmcore.WasmModule}, {@link dev.wasmcore.WasmModuleOptions} and
 * {@link dev.wasmcore.WasmHostFunction} instead of calling these methods directly.
 *
 * <p>Every method returns a neutral value ({@code 0}, {@code false}, {@code null} or
 * nothing) and leaves a pending {@code dev.wasmcore.WasmExecutionException} in the
 * JVM when something goes wrong; the Rust side never panics across the JNI boundary.
 * The method names below must match the exported symbols in
 * {@code rust-runtime/src/lib.rs}
 * ({@code Java_dev_wasmcore_internal_NativeBindings_<method>}). None of the methods are
 * overloaded, so the JNI names need no signature mangling.
 */
public final class NativeBindings {

    private NativeBindings() {
    }

    /**
     * Compiles and instantiates a module with the given per-call fuel budget and host
     * callbacks, returning its handle ({@code 0} on failure).
     *
     * @param wasmBytes     the WebAssembly binary
     * @param fuelLimit     positive per-call fuel budget
     * @param hostModules   import module names, parallel to {@code hostNames}/{@code hostCallbacks}
     * @param hostNames     import function names
     * @param hostCallbacks Java objects with an {@code int invoke(int, int)} method
     * @return a positive handle, or {@code 0} if an exception was thrown
     */
    public static native long load(
            byte[] wasmBytes,
            long fuelLimit,
            String[] hostModules,
            String[] hostNames,
            Object[] hostCallbacks);

    /**
     * Compiles {@code wasmBytes} and atomically swaps it into the slot behind
     * {@code handle}, re-applying the fuel budget and host callbacks. The old instance is
     * dropped after the swap.
     *
     * @param handle        an existing module handle
     * @param wasmBytes     the replacement WebAssembly binary
     * @param fuelLimit     positive per-call fuel budget
     * @param hostModules   import module names
     * @param hostNames     import function names
     * @param hostCallbacks Java objects with an {@code int invoke(int, int)} method
     * @return {@code true} if the instance was swapped, {@code false} if the handle is
     *         not loaded; {@code false} with a pending exception if compilation failed
     */
    public static native boolean reload(
            long handle,
            byte[] wasmBytes,
            long fuelLimit,
            String[] hostModules,
            String[] hostNames,
            Object[] hostCallbacks);

    /**
     * Removes the module behind {@code handle} from the handle table and drops it.
     * Unknown handles are ignored.
     *
     * @param handle the handle to unload
     */
    public static native void unload(long handle);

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
     * Calls an exported {@code (f64, f64) -> f64} function.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param a        first argument
     * @param b        second argument
     * @return the function result, or {@code 0.0} if an exception was thrown
     */
    public static native double callDouble(long handle, String funcName, double a, double b);

    /**
     * Reports whether the module exports a function or other item with this name.
     *
     * @param handle the module handle
     * @param name   the export name to look for
     * @return {@code true} if the export exists; {@code false} otherwise (or on error)
     */
    public static native boolean hasExport(long handle, String name);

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
}
