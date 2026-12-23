package dev.wasmcore;

import java.util.Objects;

/**
 * Description of one import of a loaded WebAssembly module, as returned by
 * {@link WasmModule#imports()}.
 *
 * @param module    the import module name, for example {@code "env"}
 * @param name      the import name, for example {@code "host_add"}
 * @param kind      the kind of external value
 * @param signature for functions a signature such as {@code (i32, i32) -> i32}; for other
 *                  kinds a short type description
 */
public record WasmImport(String module, String name, WasmExternKind kind, String signature) {

    /**
     * Validates the components.
     *
     * @throws NullPointerException if any component is {@code null}
     */
    public WasmImport {
        Objects.requireNonNull(module, "module");
        Objects.requireNonNull(name, "name");
        Objects.requireNonNull(kind, "kind");
        Objects.requireNonNull(signature, "signature");
    }

    static WasmImport parse(String encoded) {
        String[] parts = encoded.split("\t", 4);
        if (parts.length != 4) {
            throw new IllegalArgumentException("Malformed import description: " + encoded);
        }
        return new WasmImport(parts[0], parts[1], WasmExternKind.fromWire(parts[2]), parts[3]);
    }
}
