package dev.wasmcore;

/**
 * A Java callback that a WebAssembly module can import as a host function with the
 * signature {@code (i32, i32) -> ()} (for example a logging or notification hook).
 *
 * <p>Bind it with {@link WasmModuleOptions#withVoidHostFunction(String, String, WasmHostFunctionVoid)}
 * or {@link HostFunctionBinding#ofVoid(String, String, WasmHostFunctionVoid)}. Error and
 * re-entrancy behaviour matches {@link WasmHostFunction}: thrown exceptions become
 * {@link WasmHostException} on the calling Java thread.
 */
@FunctionalInterface
public interface WasmHostFunctionVoid {

    /**
     * Handles one call from guest code.
     *
     * @param a first {@code i32} argument
     * @param b second {@code i32} argument
     */
    void invoke(int a, int b);
}
