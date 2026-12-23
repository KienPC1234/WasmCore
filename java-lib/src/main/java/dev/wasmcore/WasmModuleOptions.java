package dev.wasmcore;

import java.util.ArrayList;
import java.util.List;
import java.util.Objects;

/**
 * Immutable per-module configuration used when loading (and hot-reloading) a module:
 * the per-call fuel budget and the host functions the guest may import.
 *
 * <p>Start from {@link #defaults()} and derive new instances with the {@code with...}
 * methods; instances are immutable and safe to share:
 * <pre>{@code
 * WasmModuleOptions options = WasmModuleOptions.defaults()
 *         .withFuelLimit(2_000_000)
 *         .withHostFunction("env", "host_add", (a, b) -> a + b);
 * try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
 *     ...
 * }
 * }</pre>
 *
 * <p>{@link WasmModule#hotReload()} re-applies the same options (fuel budget and host
 * bindings) when it instantiates the replacement binary.
 */
public final class WasmModuleOptions {

    /** Default per-call fuel budget, in Wasmtime fuel units. */
    public static final long DEFAULT_FUEL_LIMIT = 10_000_000L;

    private static final WasmModuleOptions DEFAULTS =
            new WasmModuleOptions(DEFAULT_FUEL_LIMIT, List.of());

    private final long fuelLimit;
    private final List<HostFunctionBinding> hostFunctions;

    private WasmModuleOptions(long fuelLimit, List<HostFunctionBinding> hostFunctions) {
        this.fuelLimit = fuelLimit;
        this.hostFunctions = hostFunctions;
    }

    /**
     * Returns the default configuration: {@link #DEFAULT_FUEL_LIMIT} fuel units per call
     * and no host functions.
     *
     * @return the shared default options
     */
    public static WasmModuleOptions defaults() {
        return DEFAULTS;
    }

    /**
     * Returns the fuel budget granted to each guest call.
     *
     * @return fuel units per call
     */
    public long fuelLimit() {
        return fuelLimit;
    }

    /**
     * Returns the host functions exposed to the guest.
     *
     * @return immutable list of host-function bindings
     */
    public List<HostFunctionBinding> hostFunctions() {
        return hostFunctions;
    }

    /**
     * Returns a copy of these options with a different per-call fuel budget.
     *
     * @param fuelLimit positive number of Wasmtime fuel units granted to each call
     * @return updated options (this instance is not modified)
     * @throws IllegalArgumentException if {@code fuelLimit} is zero or negative
     */
    public WasmModuleOptions withFuelLimit(long fuelLimit) {
        if (fuelLimit <= 0) {
            throw new IllegalArgumentException("fuelLimit must be positive, got " + fuelLimit);
        }
        return new WasmModuleOptions(fuelLimit, hostFunctions);
    }

    /**
     * Returns a copy of these options with one more host-function binding.
     *
     * @param binding binding to add
     * @return updated options (this instance is not modified)
     * @throws NullPointerException if {@code binding} is {@code null}
     */
    public WasmModuleOptions withHostFunction(HostFunctionBinding binding) {
        Objects.requireNonNull(binding, "binding");
        List<HostFunctionBinding> updated = new ArrayList<>(hostFunctions.size() + 1);
        updated.addAll(hostFunctions);
        updated.add(binding);
        return new WasmModuleOptions(fuelLimit, List.copyOf(updated));
    }

    /**
     * Returns a copy of these options with one more host-function binding.
     *
     * @param module   import module name, for example {@code "env"}
     * @param name     import function name, for example {@code "host_add"}
     * @param function Java callback with signature {@code (i32, i32) -> i32}
     * @return updated options (this instance is not modified)
     * @throws NullPointerException     if any argument is {@code null}
     * @throws IllegalArgumentException if {@code module} or {@code name} is empty
     */
    public WasmModuleOptions withHostFunction(String module, String name, WasmHostFunction function) {
        return withHostFunction(HostFunctionBinding.of(module, name, function));
    }

    @Override
    public String toString() {
        return "WasmModuleOptions[fuelLimit=" + fuelLimit + ", hostFunctions=" + hostFunctions + "]";
    }
}
