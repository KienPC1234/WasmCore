package dev.wasmcore;

/**
 * Thrown when a WASI guest calls {@code proc_exit(code)}.
 *
 * <p>Calling {@code proc_exit} never terminates the JVM; it unwinds the guest call and
 * surfaces the guest's exit status via {@link #exitCode()}. The module stays usable
 * afterwards.
 */
public class WasmExitException extends WasmTrapException {

    private static final long serialVersionUID = 1L;

    private final int exitCode;

    /**
     * Creates an exit exception from the native bridge.
     *
     * @param message      full failure message
     * @param functionName name of the exported function that was called
     * @param exitCode     status code passed to {@code proc_exit}
     */
    public WasmExitException(String message, String functionName, int exitCode) {
        super(message, functionName, TrapKind.EXIT);
        this.exitCode = exitCode;
    }

    /**
     * Returns the status code passed to {@code proc_exit}.
     *
     * @return the guest exit code
     */
    public int exitCode() {
        return exitCode;
    }
}
