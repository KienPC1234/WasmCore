package dev.wasmcore;

/**
 * A Java callback that a WebAssembly module can import as a host function with the
 * signature {@code (f64, f64) -> f64}.
 *
 * <p>Bind it with {@link WasmModuleOptions#withDoubleHostFunction(String, String, WasmHostFunctionDouble)}
 * or {@link HostFunctionBinding#ofDouble(String, String, WasmHostFunctionDouble)}. Error
 * and re-entrancy behaviour matches {@link WasmHostFunction}: thrown exceptions become
 * {@link WasmHostException} on the calling Java thread.
 */
@FunctionalInterface
public interface WasmHostFunctionDouble {

    /**
     * Handles one call from guest code.
     *
     * @param a first {@code f64} argument
     * @param b second {@code f64} argument
     * @return the {@code f64} value returned to the guest
     */
    double invoke(double a, double b);
}
