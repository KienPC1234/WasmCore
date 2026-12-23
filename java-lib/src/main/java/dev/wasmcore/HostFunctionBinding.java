package dev.wasmcore;

import java.util.Objects;

/**
 * Binds a Java host-function callback to a WebAssembly import name.
 *
 * <p>When a module imports {@code module.name} with the signature matching the chosen
 * callback type, each call from the guest is dispatched to the Java callback:
 * <ul>
 *   <li>{@link #of(String, String, WasmHostFunction)} — {@code (i32, i32) -> i32}</li>
 *   <li>{@link #ofLong(String, String, WasmHostFunctionLong)} — {@code (i64, i64) -> i64}</li>
 *   <li>{@link #ofDouble(String, String, WasmHostFunctionDouble)} — {@code (f64, f64) -> f64}</li>
 *   <li>{@link #ofVoid(String, String, WasmHostFunctionVoid)} — {@code (i32, i32) -> ()}</li>
 *   <li>{@link #ofMemory(String, String, WasmHostFunctionWithMemory)} —
 *       {@code (i32, i32) -> i32} with access to the calling guest's linear memory</li>
 * </ul>
 *
 * <p>Instances are immutable and compare by value (module, name, kind and callback identity).
 */
public final class HostFunctionBinding {

    /** The supported guest-visible callback signatures. */
    public enum Kind {
        /** {@code (i32, i32) -> i32} — {@link WasmHostFunction}. */
        INT2_INT,
        /** {@code (i64, i64) -> i64} — {@link WasmHostFunctionLong}. */
        LONG2_LONG,
        /** {@code (f64, f64) -> f64} — {@link WasmHostFunctionDouble}. */
        DOUBLE2_DOUBLE,
        /** {@code (i32, i32) -> ()} — {@link WasmHostFunctionVoid}. */
        INT2_VOID,
        /** {@code (WasmHostContext, i32, i32) -> i32} — {@link WasmHostFunctionWithMemory}. */
        INT2_INT_WITH_MEMORY
    }

    private final String module;
    private final String name;
    private final Kind kind;
    private final Object function;

    private HostFunctionBinding(String module, String name, Kind kind, Object function) {
        this.module = requireName(module, "module");
        this.name = requireName(name, "name");
        this.kind = Objects.requireNonNull(kind, "kind");
        this.function = Objects.requireNonNull(function, "function");
    }

    private static String requireName(String value, String label) {
        Objects.requireNonNull(value, label);
        if (value.isEmpty()) {
            throw new IllegalArgumentException(label + " must not be empty");
        }
        return value;
    }

    /**
     * Binds a {@code (i32, i32) -> i32} callback.
     *
     * @param module   import module name, for example {@code "env"}
     * @param name     import function name, for example {@code "host_add"}
     * @param function Java implementation invoked for each guest call
     * @return the binding
     */
    public static HostFunctionBinding of(String module, String name, WasmHostFunction function) {
        return new HostFunctionBinding(module, name, Kind.INT2_INT, function);
    }

    /**
     * Binds a {@code (i64, i64) -> i64} callback.
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java implementation invoked for each guest call
     * @return the binding
     */
    public static HostFunctionBinding ofLong(String module, String name, WasmHostFunctionLong function) {
        return new HostFunctionBinding(module, name, Kind.LONG2_LONG, function);
    }

    /**
     * Binds a {@code (f64, f64) -> f64} callback.
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java implementation invoked for each guest call
     * @return the binding
     */
    public static HostFunctionBinding ofDouble(String module, String name, WasmHostFunctionDouble function) {
        return new HostFunctionBinding(module, name, Kind.DOUBLE2_DOUBLE, function);
    }

    /**
     * Binds a {@code (i32, i32) -> ()} callback.
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java implementation invoked for each guest call
     * @return the binding
     */
    public static HostFunctionBinding ofVoid(String module, String name, WasmHostFunctionVoid function) {
        return new HostFunctionBinding(module, name, Kind.INT2_VOID, function);
    }

    /**
     * Binds a {@code (i32, i32) -> i32} callback that can also read and write the calling
     * guest's linear memory through its {@link WasmHostContext} argument.
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java implementation invoked for each guest call
     * @return the binding
     */
    public static HostFunctionBinding ofMemory(String module, String name, WasmHostFunctionWithMemory function) {
        return new HostFunctionBinding(module, name, Kind.INT2_INT_WITH_MEMORY, function);
    }

    /**
     * Returns the import module name.
     *
     * @return the module name
     */
    public String module() {
        return module;
    }

    /**
     * Returns the import function name.
     *
     * @return the function name
     */
    public String name() {
        return name;
    }

    /**
     * Returns the callback signature kind.
     *
     * @return the binding kind
     */
    public Kind kind() {
        return kind;
    }

    /**
     * Returns the callback object. Its type depends on {@link #kind()}: one of
     * {@link WasmHostFunction}, {@link WasmHostFunctionLong}, {@link WasmHostFunctionDouble},
     * {@link WasmHostFunctionVoid} or {@link WasmHostFunctionWithMemory}.
     *
     * @return the callback object
     */
    public Object function() {
        return function;
    }

    @Override
    public boolean equals(Object other) {
        if (this == other) {
            return true;
        }
        if (!(other instanceof HostFunctionBinding that)) {
            return false;
        }
        return module.equals(that.module)
                && name.equals(that.name)
                && kind == that.kind
                && function.equals(that.function);
    }

    @Override
    public int hashCode() {
        return Objects.hash(module, name, kind, function);
    }

    @Override
    public String toString() {
        return "HostFunctionBinding[module=" + module + ", name=" + name + ", kind=" + kind + "]";
    }
}
