package dev.wasmcore;

/**
 * Thrown when a WebAssembly module cannot be read, compiled or instantiated.
 *
 * <p>Covers unreadable module files, invalid or truncated WebAssembly binaries,
 * unsupported Wasmtime features, modules whose imports have no matching host binding,
 * modules whose initial memory exceeds the configured limit, and traps raised while a
 * module's {@code start} function runs during instantiation.
 *
 * @see WasmExecutionException
 */
public class WasmLoadException extends WasmExecutionException {

    private static final long serialVersionUID = 1L;

    /**
     * Creates an exception with a descriptive message.
     *
     * @param message human-readable description of the failure
     */
    public WasmLoadException(String message) {
        super(message);
    }

    /**
     * Creates an exception with a descriptive message and an underlying cause.
     *
     * @param message human-readable description of the failure
     * @param cause   the underlying failure, typically an I/O error
     */
    public WasmLoadException(String message, Throwable cause) {
        super(message, cause);
    }
}
