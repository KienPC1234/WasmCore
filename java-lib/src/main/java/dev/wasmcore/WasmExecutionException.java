package dev.wasmcore;

/**
 * Thrown when a WebAssembly module cannot be loaded, reloaded or executed.
 *
 * <p>This single unchecked exception covers every guest-side failure:
 * <ul>
 *   <li>invalid or unsupported WebAssembly binaries,</li>
 *   <li>missing exports or exported functions with an unexpected signature,</li>
 *   <li>guest traps such as {@code unreachable} or integer division by zero,</li>
 *   <li>fuel exhaustion (runaway guest code such as an infinite loop),</li>
 *   <li>failures inside the native runtime itself, including caught native panics.</li>
 * </ul>
 *
 * <p>Traps and fuel exhaustion never corrupt the runtime: the module stays usable and
 * later calls start with a fresh fuel budget.
 */
public class WasmExecutionException extends RuntimeException {

    private static final long serialVersionUID = 1L;

    /**
     * Creates an exception with a descriptive message.
     *
     * @param message human-readable description of the failure
     */
    public WasmExecutionException(String message) {
        super(message);
    }

    /**
     * Creates an exception with a descriptive message and an underlying cause.
     *
     * @param message human-readable description of the failure
     * @param cause   the underlying failure, typically an I/O error
     */
    public WasmExecutionException(String message, Throwable cause) {
        super(message, cause);
    }
}
