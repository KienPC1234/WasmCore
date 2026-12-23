package dev.wasmcore;

/**
 * Thrown when a guest call exhausts its per-call fuel budget
 * ({@link WasmModuleOptions#fuelLimit()}).
 *
 * <p>Fuel bounds the number of instructions a guest may execute per call, so a runaway
 * loop such as {@code loop { br 0 }} is terminated and reported as this exception.
 * {@link #fuelLimit()} returns the configured budget. The module stays usable and the
 * next call starts with a fresh budget.
 */
public class WasmFuelExhaustedException extends WasmTrapException {

    private static final long serialVersionUID = 1L;

    private final long fuelLimit;

    /**
     * Creates a fuel-exhaustion exception from the native bridge.
     *
     * @param message      full failure message
     * @param functionName name of the exported function that was called
     * @param fuelLimit    the per-call fuel budget that was exhausted
     */
    public WasmFuelExhaustedException(String message, String functionName, long fuelLimit) {
        super(message, functionName, TrapKind.FUEL_EXHAUSTED);
        this.fuelLimit = fuelLimit;
    }

    /**
     * Returns the per-call fuel budget that was exhausted.
     *
     * @return fuel limit in Wasmtime fuel units
     */
    public long fuelLimit() {
        return fuelLimit;
    }
}
