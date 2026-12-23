package dev.wasmcore;

import java.util.Objects;

/**
 * Description of one export of a loaded WebAssembly module, as returned by
 * {@link WasmModule#exports()}.
 *
 * @param name      the export name
 * @param kind      the kind of external value
 * @param signature for functions a signature such as {@code (i32, i32) -> i32} (multi-value
 *                  results look like {@code (i32, i64)}); for memory, table and global a
 *                  short type description such as {@code min=1 pages, max=unbounded}
 */
public record WasmExport(String name, WasmExternKind kind, String signature) {

    /**
     * Validates the components.
     *
     * @throws NullPointerException if any component is {@code null}
     */
    public WasmExport {
        Objects.requireNonNull(name, "name");
        Objects.requireNonNull(kind, "kind");
        Objects.requireNonNull(signature, "signature");
    }

    static WasmExport parse(String encoded) {
        String[] parts = encoded.split("\t", 4);
        if (parts.length != 4) {
            throw new IllegalArgumentException("Malformed export description: " + encoded);
        }
        return new WasmExport(parts[1], WasmExternKind.fromWire(parts[2]), parts[3]);
    }
}
