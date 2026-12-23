package dev.wasmcore;

/**
 * A Java callback that a WebAssembly module can import as a host function with the
 * signature {@code (i32, i32) -> i32} that also receives access to the calling guest's
 * linear memory.
 *
 * <p>This makes it possible to implement host functions that exchange strings or byte
 * buffers with the guest, for example a logging hook:
 * <pre>{@code
 * WasmModuleOptions options = WasmModuleOptions.defaults()
 *         .withMemoryHostFunction("env", "log", (memory, ptr, len) -> {
 *             System.out.println(memory.readString(ptr, len));
 *             return 0;
 *         });
 * }</pre>
 *
 * <p>The {@link WasmHostContext} is only valid on the calling thread for the duration
 * of the invocation; do not store it or hand it to other threads. The module must export
 * its linear memory as {@code memory}. Error and re-entrancy behaviour matches
 * {@link WasmHostFunction}: thrown exceptions become {@link WasmHostException} on the
 * calling Java thread.
 */
@FunctionalInterface
public interface WasmHostFunctionWithMemory {

    /**
     * Handles one call from guest code.
     *
     * @param memory view of the calling guest's linear memory (valid only during this call)
     * @param a      first {@code i32} argument
     * @param b      second {@code i32} argument
     * @return the {@code i32} value returned to the guest
     */
    int invoke(WasmHostContext memory, int a, int b);
}
