package dev.wasmcore;

/**
 * Kind of a WebAssembly export or import described by {@link WasmExport} and
 * {@link WasmImport}.
 */
public enum WasmExternKind {
    /** A function; its signature looks like {@code (i32, i32) -> i32}. */
    FUNCTION,
    /** Linear memory; its signature looks like {@code min=1 pages, max=unbounded}. */
    MEMORY,
    /** A table; its signature looks like {@code funcref min=0, max=unbounded}. */
    TABLE,
    /** A global; its signature looks like {@code i32 mutable}. */
    GLOBAL,
    /** Any other external kind (for example a tag). */
    OTHER;

    static WasmExternKind fromWire(String wire) {
        if (wire == null) {
            return OTHER;
        }
        return switch (wire) {
            case "function" -> FUNCTION;
            case "memory" -> MEMORY;
            case "table" -> TABLE;
            case "global" -> GLOBAL;
            default -> OTHER;
        };
    }
}
