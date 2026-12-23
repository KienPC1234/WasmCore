package dev.wasmcore;

/**
 * Thrown when a guest call runs longer than its configured wall-clock timeout
 * ({@link WasmModuleOptions#withTimeout(java.time.Duration)}).
 *
 * <p>Timeouts are enforced with Wasmtime epoch interruption, so they are noticed within
 * roughly 10 ms of the deadline (and only while guest code is executing, not while a
 * Java host function is running). {@link #timeoutMillis()} returns the configured limit.
 * The module stays usable and the next call gets a fresh deadline.
 */
public class WasmTimeoutException extends WasmTrapException {

    private static final long serialVersionUID = 1L;

    private final long timeoutMillis;

    /**
     * Creates a timeout exception from the native bridge.
     *
     * @param message       full failure message
     * @param functionName  name of the exported function that was called
     * @param timeoutMillis the per-call timeout that elapsed, in milliseconds
     */
    public WasmTimeoutException(String message, String functionName, long timeoutMillis) {
        super(message, functionName, TrapKind.TIMEOUT);
        this.timeoutMillis = timeoutMillis;
    }

    /**
     * Returns the per-call wall-clock timeout that elapsed.
     *
     * @return timeout in milliseconds
     */
    public long timeoutMillis() {
        return timeoutMillis;
    }
}
