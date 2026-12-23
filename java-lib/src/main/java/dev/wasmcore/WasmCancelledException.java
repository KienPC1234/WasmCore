package dev.wasmcore;

/**
 * Thrown when an in-flight guest call is cancelled through {@link WasmModule#cancel()}.
 *
 * <p>Cancellation is asynchronous and thread-safe: another thread calls
 * {@code module.cancel()} while a call is running, and the call fails with this
 * exception within roughly 10 ms. Cancellation is only noticed while guest code is
 * executing (not while a Java host function is running). The module stays usable and
 * the next call starts with the cancellation flag cleared.
 */
public class WasmCancelledException extends WasmTrapException {

    private static final long serialVersionUID = 1L;

    /**
     * Creates a cancellation exception from the native bridge.
     *
     * @param message      full failure message
     * @param functionName name of the exported function that was being called
     */
    public WasmCancelledException(String message, String functionName) {
        super(message, functionName, TrapKind.CANCELLED);
    }
}
