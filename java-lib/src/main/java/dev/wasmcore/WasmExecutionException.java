package dev.wasmcore;

/**
 * Base class for every failure reported by WasmCore while loading, reloading or
 * executing a WebAssembly module.
 *
 * <p>More specific subclasses are thrown where the failure has a clear category:
 * <ul>
 *   <li>{@link WasmLoadException} – unreadable files, invalid binaries, missing imports,
 *       initial memory over the limit, traps during instantiation,</li>
 *   <li>{@link WasmTrapException} – guest traps, with {@link WasmTrapException#kind()} and
 *       {@link WasmTrapException#functionName()},</li>
 *   <li>{@link WasmFuelExhaustedException} – per-call fuel budget exhausted,</li>
 *   <li>{@link WasmTimeoutException} – per-call wall-clock timeout elapsed,</li>
 *   <li>{@link WasmCancelledException} – cancelled via {@link WasmModule#cancel()},</li>
 *   <li>{@link WasmHostException} – a Java host callback threw.</li>
 * </ul>
 *
 * <p>This base class itself is used for the remaining failures: missing exports or
 * exported functions with an unexpected signature, unknown/closed handles, invalid
 * arguments and failures inside the native runtime itself, including caught native panics.
 *
 * <p>Failures never corrupt the runtime: the module stays usable and later calls start
 * with a fresh fuel budget and deadline.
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
