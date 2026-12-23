package dev.wasmcore;

import java.util.ArrayList;
import java.util.List;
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
        INT2_INT_WITH_MEMORY,
        /** Dynamic signature (0..8 params, 0..4 results) — {@link WasmDynamicHostFunction}. */
        DYNAMIC
    }

    /** Maximum number of parameters accepted by {@link #ofDynamic}. */
    public static final int MAX_DYNAMIC_PARAMS = 8;

    /** Maximum number of results accepted by {@link #ofDynamic}. */
    public static final int MAX_DYNAMIC_RESULTS = 4;

    private final String module;
    private final String name;
    private final Kind kind;
    private final Object function;
    private final List<WasmValType> paramTypes;
    private final List<WasmValType> resultTypes;

    private HostFunctionBinding(String module, String name, Kind kind, Object function) {
        this(module, name, kind, function, List.of(), List.of());
    }

    private HostFunctionBinding(
            String module,
            String name,
            Kind kind,
            Object function,
            List<WasmValType> paramTypes,
            List<WasmValType> resultTypes) {
        this.module = requireName(module, "module");
        this.name = requireName(name, "name");
        this.kind = Objects.requireNonNull(kind, "kind");
        this.function = Objects.requireNonNull(function, "function");
        this.paramTypes = paramTypes;
        this.resultTypes = resultTypes;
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
     * Binds a dynamic-signature host function supporting 0 to {@value #MAX_DYNAMIC_PARAMS}
     * parameters and 0 to {@value #MAX_DYNAMIC_RESULTS} return values.
     *
     * @param module   import module name
     * @param name     import function name
     * @param params   parameter types (0..8 elements)
     * @param results  result types (0..4 elements)
     * @param function Java implementation invoked for each guest call
     * @return the binding
     * @throws NullPointerException     if any argument or type element is {@code null}
     * @throws IllegalArgumentException if {@code module}/{@code name} is empty or arity limits are exceeded
     */
    public static HostFunctionBinding ofDynamic(
            String module,
            String name,
            List<WasmValType> params,
            List<WasmValType> results,
            WasmDynamicHostFunction function) {
        Objects.requireNonNull(params, "params");
        Objects.requireNonNull(results, "results");
        if (params.size() > MAX_DYNAMIC_PARAMS) {
            throw new IllegalArgumentException(
                    "dynamic host function supports at most " + MAX_DYNAMIC_PARAMS
                            + " parameters, got " + params.size());
        }
        if (results.size() > MAX_DYNAMIC_RESULTS) {
            throw new IllegalArgumentException(
                    "dynamic host function supports at most " + MAX_DYNAMIC_RESULTS
                            + " results, got " + results.size());
        }
        List<WasmValType> paramCopy = copyTypes(params, "params");
        List<WasmValType> resultCopy = copyTypes(results, "results");
        return new HostFunctionBinding(module, name, Kind.DYNAMIC, function, paramCopy, resultCopy);
    }

    private static List<WasmValType> copyTypes(List<WasmValType> types, String label) {
        if (types.isEmpty()) {
            return List.of();
        }
        List<WasmValType> copy = new ArrayList<>(types.size());
        for (int i = 0; i < types.size(); i++) {
            copy.add(Objects.requireNonNull(types.get(i), label + "[" + i + "]"));
        }
        return List.copyOf(copy);
    }

    /**
     * Returns the declared parameter types for {@link Kind#DYNAMIC} bindings, or an empty
     * list for fixed-arity bindings.
     */
    public List<WasmValType> paramTypes() {
        return paramTypes;
    }

    /**
     * Returns the declared result types for {@link Kind#DYNAMIC} bindings, or an empty
     * list for fixed-arity bindings.
     */
    public List<WasmValType> resultTypes() {
        return resultTypes;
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
                && function.equals(that.function)
                && paramTypes.equals(that.paramTypes)
                && resultTypes.equals(that.resultTypes);
    }

    @Override
    public int hashCode() {
        return Objects.hash(module, name, kind, function, paramTypes, resultTypes);
    }

    @Override
    public String toString() {
        if (kind == Kind.DYNAMIC) {
            return "HostFunctionBinding[module=" + module + ", name=" + name
                    + ", kind=" + kind + ", params=" + paramTypes
                    + ", results=" + resultTypes + "]";
        }
        return "HostFunctionBinding[module=" + module + ", name=" + name + ", kind=" + kind + "]";
    }
}
