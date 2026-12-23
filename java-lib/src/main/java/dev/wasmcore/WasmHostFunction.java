package dev.wasmcore;

/**
 * A Java callback that a WebAssembly module can import as a host function with the
 * signature {@code (i32, i32) -> i32}.
 *
 * <p>Bind an implementation to an import name with {@link HostFunctionBinding} and pass
 * the bindings through {@link WasmModuleOptions} to
 * {@link WasmCore#loadModule(java.nio.file.Path, WasmModuleOptions)}:
 * <pre>{@code
 * WasmModuleOptions options = WasmModuleOptions.defaults()
 *         .withHostFunction("env", "host_add", (a, b) -> a + b);
 * try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
 *     int result = module.callInt("call_host_add", 20, 22); // guest calls env.host_add
 * }
 * }</pre>
 *
 * <h2>Errors</h2>
 * <p>If {@link #invoke(int, int)} throws, the exception is caught by the native bridge,
 * the guest call traps, and the Java thread that called into the module receives a
 * {@link WasmExecutionException} whose message contains the thrown exception's
 * {@code toString()} text.
 *
 * <h2>Re-entrancy</h2>
 * <p>A host function runs while its module is executing. Calling back into the
 * <em>same</em> {@link WasmModule} from inside {@code invoke} is rejected with
 * {@link IllegalStateException} (which then surfaces as a {@link WasmExecutionException}
 * from the outer call) instead of deadlocking. Calling a <em>different</em> module is
 * allowed.
 */
@FunctionalInterface
public interface WasmHostFunction {

    /**
     * Handles one call from guest code.
     *
     * @param a first {@code i32} argument
     * @param b second {@code i32} argument
     * @return the {@code i32} value returned to the guest
     */
    int invoke(int a, int b);
}
