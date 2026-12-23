package dev.wasmcore;

/**
 * A dynamic-signature Java callback that a WebAssembly module can import with 0 to 8
 * parameters and 0 to 4 return values ({@link WasmValType}).
 *
 * <p>Bind an implementation with
 * {@link HostFunctionBinding#ofDynamic(String, String, java.util.List, java.util.List, WasmDynamicHostFunction)}:
 * <pre>{@code
 * HostFunctionBinding setBlock = HostFunctionBinding.ofDynamic(
 *         "mc", "set_block",
 *         List.of(WasmValType.I32, WasmValType.I32, WasmValType.I32, WasmValType.I32),
 *         List.of(WasmValType.I32),
 *         (ctx, args) -> {
 *             int x = (Integer) args[0];
 *             int y = (Integer) args[1];
 *             int z = (Integer) args[2];
 *             int blockId = (Integer) args[3];
 *             world.setBlock(x, y, z, blockId);
 *             return new Object[]{1};
 *         });
 * }</pre>
 *
 * <p>The {@link WasmHostContext} is valid only on the calling thread for the duration of
 * the invocation (and only when the module exports linear memory named {@code memory}).
 * For 0-result functions, return either {@code null} or an empty {@code Object[0]}.
 * Thrown exceptions become {@link WasmHostException} on the calling Java thread.
 */
@FunctionalInterface
public interface WasmDynamicHostFunction {

    /**
     * Handles one dynamic call from guest code.
     *
     * @param context view of the calling guest's linear memory (valid only during this call)
     * @param args    boxed guest arguments matching the declared parameter types
     * @return boxed results matching the declared result types ({@code null} or empty for 0 results)
     */
    Object[] call(WasmHostContext context, Object[] args);
}
