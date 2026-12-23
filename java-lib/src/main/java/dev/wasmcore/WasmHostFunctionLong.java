package dev.wasmcore;

/**
 * A Java callback that a WebAssembly module can import as a host function with the
 * signature {@code (i64, i64) -> i64}.
 *
 * <p>Bind it with {@link WasmModuleOptions#withLongHostFunction(String, String, WasmHostFunctionLong)}
 * or {@link HostFunctionBinding#ofLong(String, String, WasmHostFunctionLong)}. Error and
 * re-entrancy behaviour matches {@link WasmHostFunction}: thrown exceptions become
 * {@link WasmHostException} on the calling Java thread.
 */
@FunctionalInterface
public interface WasmHostFunctionLong {

    /**
     * Handles one call from guest code.
     *
     * @param a first {@code i64} argument
     * @param b second {@code i64} argument
     * @return the {@code i64} value returned to the guest
     */
    long invoke(long a, long b);
}
