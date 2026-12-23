package dev.wasmcore;

import java.util.Objects;

/**
 * Binds a Java {@link WasmHostFunction} to a WebAssembly import name.
 *
 * <p>When a module imports {@code module.name} as
 * {@code (func (param i32 i32) (result i32))}, each call from the guest is dispatched
 * to {@code function.invoke(a, b)}.
 *
 * @param module   import module name, for example {@code "env"}
 * @param name     import function name, for example {@code "host_add"}
 * @param function Java implementation invoked for each guest call
 */
public record HostFunctionBinding(String module, String name, WasmHostFunction function) {

    /**
     * Validates the binding components.
     *
     * @throws NullPointerException     if any component is {@code null}
     * @throws IllegalArgumentException if {@code module} or {@code name} is empty
     */
    public HostFunctionBinding {
        Objects.requireNonNull(module, "module");
        Objects.requireNonNull(name, "name");
        Objects.requireNonNull(function, "function");
        if (module.isEmpty()) {
            throw new IllegalArgumentException("module must not be empty");
        }
        if (name.isEmpty()) {
            throw new IllegalArgumentException("name must not be empty");
        }
    }

    /**
     * Convenience factory for {@code new HostFunctionBinding(module, name, function)}.
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java callback with signature {@code (i32, i32) -> i32}
     * @return the binding
     */
    public static HostFunctionBinding of(String module, String name, WasmHostFunction function) {
        return new HostFunctionBinding(module, name, function);
    }
}
