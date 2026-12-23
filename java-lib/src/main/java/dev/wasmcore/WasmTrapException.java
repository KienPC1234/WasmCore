package dev.wasmcore;

/**
 * Thrown when guest WebAssembly code traps while executing an exported function.
 *
 * <p>Use {@link #kind()} for a structured classification of the trap and
 * {@link #functionName()} for the export that was being called. More specific
 * subclasses exist for the common cases:
 * <ul>
 *   <li>{@link WasmFuelExhaustedException} – per-call fuel budget exhausted,</li>
 *   <li>{@link WasmTimeoutException} – per-call wall-clock timeout elapsed,</li>
 *   <li>{@link WasmCancelledException} – cancelled through {@link WasmModule#cancel()},</li>
 *   <li>{@link WasmHostException} – a Java host callback threw.</li>
 * </ul>
 *
 * <p>Traps never corrupt a module: it remains usable and the next call starts with a
 * fresh fuel budget and deadline.
 */
public class WasmTrapException extends WasmExecutionException {

    private static final long serialVersionUID = 1L;

    /** Structured classification of a guest trap. */
    public enum TrapKind {
        /** The wasm {@code unreachable} instruction was executed (also Rust panics under {@code panic = "abort"}). */
        UNREACHABLE,
        /** Integer division by zero. */
        INTEGER_DIVIDE_BY_ZERO,
        /** Integer arithmetic overflow (for example {@code i32::MIN / -1}). */
        INTEGER_OVERFLOW,
        /** A float-to-integer conversion failed. */
        INVALID_CONVERSION,
        /** Out-of-bounds linear memory access. */
        OUT_OF_BOUNDS_MEMORY,
        /** Out-of-bounds table access. */
        OUT_OF_BOUNDS_TABLE,
        /** Indirect call to an uninitialized table element. */
        UNINITIALIZED_ELEMENT,
        /** Indirect call signature mismatch. */
        INDIRECT_CALL_TYPE_MISMATCH,
        /** Call stack exhausted. */
        STACK_EXHAUSTED,
        /** Unaligned atomic memory access. */
        UNALIGNED_ATOMIC,
        /** The guest exceeded its memory/table budget ({@link WasmModuleOptions#memoryLimitBytes()}). */
        OUT_OF_MEMORY,
        /** The per-call fuel budget was exhausted. */
        FUEL_EXHAUSTED,
        /** The per-call wall-clock timeout elapsed. */
        TIMEOUT,
        /** The call was cancelled through {@link WasmModule#cancel()}. */
        CANCELLED,
        /** A Java host function threw or could not be invoked. */
        HOST_FUNCTION,
        /** A WASI guest called {@code proc_exit(code)}. */
        EXIT,
        /** Any other trap or interruption. */
        OTHER;

        static TrapKind fromWireName(String name) {
            if (name == null) {
                return OTHER;
            }
            try {
                return valueOf(name);
            } catch (IllegalArgumentException e) {
                return OTHER;
            }
        }
    }

    private final TrapKind kind;
    private final String functionName;

    /**
     * Creates a trap exception from the native bridge.
     *
     * @param message      full failure message
     * @param functionName name of the exported function that was called
     * @param trapKind     name of a {@link TrapKind} constant (unknown names map to {@link TrapKind#OTHER})
     */
    public WasmTrapException(String message, String functionName, String trapKind) {
        this(message, functionName, TrapKind.fromWireName(trapKind));
    }

    /**
     * Creates a trap exception.
     *
     * @param message      full failure message
     * @param functionName name of the exported function that was called
     * @param kind         structured trap classification
     */
    public WasmTrapException(String message, String functionName, TrapKind kind) {
        super(message);
        this.functionName = functionName == null ? "" : functionName;
        this.kind = kind == null ? TrapKind.OTHER : kind;
    }

    /**
     * Returns the structured classification of this trap.
     *
     * @return the trap kind
     */
    public TrapKind kind() {
        return kind;
    }

    /**
     * Returns the name of the exported function that was being called when the trap
     * occurred (for byte-buffer calls this is the target export, or
     * {@code wasmcore_alloc} if the guest allocator trapped).
     *
     * @return the export name
     */
    public String functionName() {
        return functionName;
    }
}
