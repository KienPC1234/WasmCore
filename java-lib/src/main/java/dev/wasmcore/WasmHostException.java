package dev.wasmcore;

/**
 * Thrown when a Java {@link WasmHostFunction} invoked by guest code throws an exception
 * or cannot be invoked.
 *
 * <p>The message contains the guest export that was called and the Java exception's
 * {@code toString()} text. {@link #hostFunction()} returns the qualified import name of
 * the failing callback (for example {@code env.host_add}); {@link #functionName()}
 * returns the guest export that triggered it. The module stays usable afterwards.
 */
public class WasmHostException extends WasmTrapException {

    private static final long serialVersionUID = 1L;

    private final String hostFunction;

    /**
     * Creates a host-function exception from the native bridge.
     *
     * @param message      full failure message
     * @param functionName name of the exported guest function that was called
     * @param hostFunction qualified name of the failing host function ({@code module.name})
     */
    public WasmHostException(String message, String functionName, String hostFunction) {
        super(message, functionName, TrapKind.HOST_FUNCTION);
        this.hostFunction = hostFunction == null ? "" : hostFunction;
    }

    /**
     * Returns the qualified import name of the host function that failed.
     *
     * @return the host function name, for example {@code "env.host_add"}
     */
    public String hostFunction() {
        return hostFunction;
    }
}
