package dev.wasmcore.internal;

/**
 * Raw JNI surface implemented by the Rust crate in {@code rust-runtime/}.
 *
 * <p><strong>Internal API.</strong> Use {@link dev.wasmcore.WasmCore} and
 * {@link dev.wasmcore.WasmModule} instead of calling these methods directly.
 *
 * <p>Every method returns a neutral value ({@code 0}, {@code false}, {@code null} or
 * nothing) and leaves a pending {@code dev.wasmcore.WasmExecutionException} in the
 * JVM when something goes wrong; the Rust side never panics across the JNI boundary.
 * The method names below must match the exported symbols in
 * {@code rust-runtime/src/lib.rs}
 * ({@code Java_dev_wasmcore_internal_NativeBindings_<method>}).
 */
public final class NativeBindings {

    private NativeBindings() {
    }

    /**
     * Compiles and instantiates a module, returning its handle ({@code 0} on failure).
     *
     * @param wasmBytes the WebAssembly binary
     * @return a positive handle, or {@code 0} if an exception was thrown
     */
    public static native long load(byte[] wasmBytes);

    /**
     * Compiles {@code wasmBytes} and atomically swaps it into the slot behind
     * {@code handle}. The old instance is dropped after the swap.
     *
     * @param handle    an existing module handle
     * @param wasmBytes the replacement WebAssembly binary
     * @return {@code true} if the instance was swapped, {@code false} if the handle is
     *         not loaded; {@code false} with a pending exception if compilation failed
     */
    public static native boolean reload(long handle, byte[] wasmBytes);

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
     * Calls an exported byte-buffer function {@code (i32, i32) -> i64} using the
     * {@code memory} / {@code wasmcore_alloc} / packed-descriptor ABI.
     *
     * @param handle   the module handle
     * @param funcName the exported function name
     * @param input    bytes copied into guest memory
     * @return a new array with the output bytes, or {@code null} if an exception was thrown
     */
    public static native byte[] callBytes(long handle, String funcName, byte[] input);
}
