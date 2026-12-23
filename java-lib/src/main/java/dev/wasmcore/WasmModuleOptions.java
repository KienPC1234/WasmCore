package dev.wasmcore;

import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.Optional;

/**
 * Immutable per-module configuration used when loading (and hot-reloading) a module:
 * fuel budget, wall-clock timeout, memory limit, maximum module size and host-function
 * bindings.
 *
 * <p>Start from {@link #defaults()} and derive new instances with the {@code with...}
 * methods; instances are immutable and safe to share:
 * <pre>{@code
 * WasmModuleOptions options = WasmModuleOptions.defaults()
 *         .withFuelLimit(2_000_000)
 *         .withTimeout(Duration.ofMillis(500))
 *         .withMemoryLimitBytes(64L * 1024 * 1024)
 *         .withHostFunction("env", "host_add", (a, b) -> a + b);
 * try (WasmModule module = WasmCore.loadModule(Path.of("guest.wasm"), options)) {
 *     ...
 * }
 * }</pre>
 *
 * <p>{@link WasmModule#hotReload()} re-applies the same options when it instantiates the
 * replacement binary. When the options are passed to
 * {@link WasmCore#compileModule(java.nio.file.Path, WasmModuleOptions)}, the compile step
 * uses the fuel mode (metered or unlimited), debug setting, input size limit and cache
 * directory. {@link CompiledModule#newInstance(WasmModuleOptions)} sets the instance's
 * limits and host bindings.
 */
public final class WasmModuleOptions {

    /** Default per-call fuel budget, in Wasmtime fuel units. */
    public static final long DEFAULT_FUEL_LIMIT = 10_000_000L;

    /** Default per-module linear-memory limit: 256 MiB. */
    public static final long DEFAULT_MEMORY_LIMIT_BYTES = 256L * 1024 * 1024;

    /** Largest allowed linear-memory limit: 4 GiB (the wasm32 address space). */
    public static final long MAX_MEMORY_LIMIT_BYTES = 4L * 1024 * 1024 * 1024;

    /** Default maximum size of a module accepted for compilation: 64 MiB. */
    public static final long DEFAULT_MAX_MODULE_BYTES = 64L * 1024 * 1024;

    /** Timeout value meaning "no wall-clock timeout". */
    public static final long NO_TIMEOUT = 0L;

    private static final WasmModuleOptions DEFAULTS = new WasmModuleOptions(
            DEFAULT_FUEL_LIMIT,
            DEFAULT_MEMORY_LIMIT_BYTES,
            NO_TIMEOUT,
            DEFAULT_MAX_MODULE_BYTES,
            List.of(),
            null,
            null,
            false);

    /** Default wall-clock timeout for {@link #trustedCompute()}: 5 seconds. */
    private static final long TRUSTED_COMPUTE_TIMEOUT_MS = 5_000L;

    /** Default fuel limit for {@link #sandboxed()}: 1,000,000 units. */
    private static final long SANDBOXED_FUEL_LIMIT = 1_000_000L;

    /** Default memory limit for {@link #sandboxed()}: 16 MiB. */
    private static final long SANDBOXED_MEMORY_LIMIT_BYTES = 16L * 1024 * 1024;

    /** Default wall-clock timeout for {@link #sandboxed()}: 50 milliseconds. */
    private static final long SANDBOXED_TIMEOUT_MS = 50L;

    private static final WasmModuleOptions TRUSTED_COMPUTE = new WasmModuleOptions(
            0L,
            DEFAULT_MEMORY_LIMIT_BYTES,
            TRUSTED_COMPUTE_TIMEOUT_MS,
            DEFAULT_MAX_MODULE_BYTES,
            List.of(),
            null,
            null,
            false);

    private static final WasmModuleOptions SANDBOXED = new WasmModuleOptions(
            SANDBOXED_FUEL_LIMIT,
            SANDBOXED_MEMORY_LIMIT_BYTES,
            SANDBOXED_TIMEOUT_MS,
            DEFAULT_MAX_MODULE_BYTES,
            List.of(),
            null,
            null,
            false);

    private final long fuelLimit;
    private final long memoryLimitBytes;
    private final long timeoutMillis;
    private final long maxModuleBytes;
    private final List<HostFunctionBinding> hostFunctions;
    private final WasiOptions wasiOptions;
    private final Path cacheDirectory;
    private final boolean debugInfo;

    private WasmModuleOptions(
            long fuelLimit,
            long memoryLimitBytes,
            long timeoutMillis,
            long maxModuleBytes,
            List<HostFunctionBinding> hostFunctions,
            WasiOptions wasiOptions,
            Path cacheDirectory,
            boolean debugInfo) {
        this.fuelLimit = fuelLimit;
        this.memoryLimitBytes = memoryLimitBytes;
        this.timeoutMillis = timeoutMillis;
        this.maxModuleBytes = maxModuleBytes;
        this.hostFunctions = hostFunctions;
        this.wasiOptions = wasiOptions;
        this.cacheDirectory = cacheDirectory;
        this.debugInfo = debugInfo;
    }

    /**
     * Returns the default configuration: {@link #DEFAULT_FUEL_LIMIT} fuel units per call,
     * a {@link #DEFAULT_MEMORY_LIMIT_BYTES} linear-memory limit, no wall-clock timeout, a
     * {@link #DEFAULT_MAX_MODULE_BYTES} input limit and no host functions.
     *
     * @return the shared default options
     */
    public static WasmModuleOptions defaults() {
        return DEFAULTS;
    }

    /**
     * Preset optimized for trusted, compute-heavy mod logic (such as chunk or noise
     * generation): disables fuel metering to run on the fast engine, keeps a 5-second
     * wall-clock timeout as a safety net, uses the default 256 MiB linear-memory limit,
     * and leaves WASI disabled.
     *
     * @return shared options preset for trusted compute workloads
     */
    public static WasmModuleOptions trustedCompute() {
        return TRUSTED_COMPUTE;
    }

    /**
     * Strict preset for untrusted or user-supplied scripts: enables fuel metering
     * (1,000,000 units per call), caps linear memory at 16 MiB, enforces a 50 ms
     * wall-clock timeout per call, and leaves WASI disabled.
     *
     * @return shared options preset for sandboxed execution
     */
    public static WasmModuleOptions sandboxed() {
        return SANDBOXED;
    }

    /**
     * Returns the fuel budget granted to each guest call.
     *
     * @return fuel units per call, or zero if fuel metering is disabled
     */
    public long fuelLimit() {
        return fuelLimit;
    }

    /**
     * Returns the maximum number of bytes of linear memory the guest may allocate.
     *
     * @return memory limit in bytes
     */
    public long memoryLimitBytes() {
        return memoryLimitBytes;
    }

    /**
     * Returns the per-call wall-clock timeout in milliseconds, or {@link #NO_TIMEOUT}
     * ({@code 0}) when no timeout is configured.
     *
     * @return timeout in milliseconds, {@code 0} for none
     */
    public long timeoutMillis() {
        return timeoutMillis;
    }

    /**
     * Returns the maximum accepted size of a WebAssembly module (binary or WAT text)
     * for compilation. Compilation runs on the host and is not covered by fuel or
     * epoch interruption, so this bounds the work a huge input can cause.
     *
     * @return maximum module size in bytes
     */
    public long maxModuleBytes() {
        return maxModuleBytes;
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
     * Returns the opt-in WASI Preview 1 configuration, or empty if WASI is disabled
     * (the default).
     *
     * @return optional WASI options
     */
    public Optional<WasiOptions> wasiOptions() {
        return Optional.ofNullable(wasiOptions);
    }

    /**
     * Returns the optional on-disk AOT cache directory for compiled modules, or empty
     * if caching is disabled (the default).
     */
    public Optional<Path> cacheDirectory() {
        return Optional.ofNullable(cacheDirectory);
    }

    /**
     * Enables opt-in on-disk AOT caching of compiled Wasmtime modules under
     * {@code cacheDirectory}. Cache entries are keyed by SHA-256 of the raw module
     * bytes, Wasmtime version, OS/arch and engine flags. Corrupted entries fall back
     * silently to normal compilation and are overwritten atomically.
     * Use a trusted directory that only trusted processes can write to, because the
     * runtime loads cached native code from this directory.
     *
     * @throws NullPointerException if {@code cacheDirectory} is {@code null}
     */
    public WasmModuleOptions withCacheDirectory(Path cacheDirectory) {
        Path normalized = Objects.requireNonNull(cacheDirectory, "cacheDirectory")
                .toAbsolutePath()
                .normalize();
        return new WasmModuleOptions(
                fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, wasiOptions, normalized, debugInfo);
    }

    /** Disables on-disk AOT caching. */
    public WasmModuleOptions withoutCacheDirectory() {
        return new WasmModuleOptions(
                fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, wasiOptions, null, debugInfo);
    }

    /**
     * Returns whether opt-in Wasmtime debug info and detailed trap backtraces are enabled.
     * Defaults to {@code false} for best release performance.
     */
    public boolean debugInfo() {
        return debugInfo;
    }

    /**
     * Enables or disables opt-in Wasmtime debug info for unstripped debug {@code .wasm}
     * builds. Uses a dedicated engine and separate AOT cache entries so release caches
     * are never contaminated.
     *
     * @param debugInfo {@code true} to enable debug info and detailed backtraces
     * @return updated options (this instance is not modified)
     */
    public WasmModuleOptions withDebugInfo(boolean debugInfo) {
        return new WasmModuleOptions(
                fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes,
                hostFunctions, wasiOptions, cacheDirectory, debugInfo);
    }

    /**
     * Returns a copy of these options with WASI Preview 1 enabled using the supplied
     * {@link WasiOptions}.
     *
     * @param wasiOptions WASI configuration to enable
     * @return updated options (this instance is not modified)
     * @throws NullPointerException if {@code wasiOptions} is {@code null}
     */
    public WasmModuleOptions withWasi(WasiOptions wasiOptions) {
        Objects.requireNonNull(wasiOptions, "wasiOptions");
        return new WasmModuleOptions(
                fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, wasiOptions, cacheDirectory, debugInfo);
    }

    /**
     * Returns a copy of these options with WASI Preview 1 disabled.
     *
     * @return updated options (this instance is not modified)
     */
    public WasmModuleOptions withoutWasi() {
        return new WasmModuleOptions(
                fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, null, cacheDirectory, debugInfo);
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
        return new WasmModuleOptions(fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, wasiOptions, cacheDirectory, debugInfo);
    }

    /**
     * Returns a copy with fuel metering disabled. Timeouts, cancellation and resource
     * limits still apply. Set a timeout if the guest must have a wall-clock bound.
     */
    public WasmModuleOptions withUnlimitedFuel() {
        return new WasmModuleOptions(0, memoryLimitBytes, timeoutMillis, maxModuleBytes,
                hostFunctions, wasiOptions, cacheDirectory, debugInfo);
    }

    /**
     * Returns a copy of these options with a different linear-memory limit.
     *
     * <p>The limit applies both to the module's initial memory (a module that needs more
     * fails to load with {@link WasmLoadException}) and to {@code memory.grow} at run
     * time (growing beyond the limit traps with {@link WasmTrapException.TrapKind#OUT_OF_MEMORY}).
     *
     * @param memoryLimitBytes allowed linear memory in bytes, from 1 to {@link #MAX_MEMORY_LIMIT_BYTES}
     * @return updated options (this instance is not modified)
     * @throws IllegalArgumentException if the limit is out of range
     */
    public WasmModuleOptions withMemoryLimitBytes(long memoryLimitBytes) {
        if (memoryLimitBytes <= 0 || memoryLimitBytes > MAX_MEMORY_LIMIT_BYTES) {
            throw new IllegalArgumentException("memoryLimitBytes must be between 1 and "
                    + MAX_MEMORY_LIMIT_BYTES + ", got " + memoryLimitBytes);
        }
        return new WasmModuleOptions(fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, wasiOptions, cacheDirectory, debugInfo);
    }

    /**
     * Returns a copy of these options with a per-call wall-clock timeout.
     *
     * <p>Timeouts are enforced through Wasmtime epoch interruption and are noticed within
     * roughly 10 ms of the deadline. A call that exceeds the deadline fails with
     * {@link WasmTimeoutException}; the module remains usable. Sub-millisecond timeouts
     * are rounded up to 1 ms.
     *
     * @param timeout positive duration allowed per guest call
     * @return updated options (this instance is not modified)
     * @throws NullPointerException     if {@code timeout} is {@code null}
     * @throws IllegalArgumentException if {@code timeout} is zero or negative
     */
    public WasmModuleOptions withTimeout(Duration timeout) {
        Objects.requireNonNull(timeout, "timeout");
        if (timeout.isZero() || timeout.isNegative()) {
            throw new IllegalArgumentException("timeout must be positive, got " + timeout);
        }
        long millis;
        try {
            millis = Math.max(1L, timeout.toMillis());
        } catch (ArithmeticException overflow) {
            millis = Long.MAX_VALUE;
        }
        return withTimeoutMillis(millis);
    }

    /**
     * Returns a copy of these options with a per-call wall-clock timeout in milliseconds.
     *
     * @param timeoutMillis timeout per call in milliseconds; {@link #NO_TIMEOUT} ({@code 0})
     *                      disables the timeout
     * @return updated options (this instance is not modified)
     * @throws IllegalArgumentException if {@code timeoutMillis} is negative
     */
    public WasmModuleOptions withTimeoutMillis(long timeoutMillis) {
        if (timeoutMillis < 0) {
            throw new IllegalArgumentException("timeoutMillis must not be negative, got " + timeoutMillis);
        }
        return new WasmModuleOptions(fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, wasiOptions, cacheDirectory, debugInfo);
    }

    /**
     * Returns a copy of these options with a different maximum accepted module size.
     *
     * <p>Modules (binary or WAT text) larger than this limit are rejected with a
     * {@link WasmLoadException} before compilation, which bounds the host CPU and memory a
     * huge input can consume. The limit applies to load, hot reload and compile.
     *
     * @param maxModuleBytes positive maximum module size in bytes
     * @return updated options (this instance is not modified)
     * @throws IllegalArgumentException if {@code maxModuleBytes} is zero or negative
     */
    public WasmModuleOptions withMaxModuleBytes(long maxModuleBytes) {
        if (maxModuleBytes <= 0) {
            throw new IllegalArgumentException("maxModuleBytes must be positive, got " + maxModuleBytes);
        }
        return new WasmModuleOptions(fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, hostFunctions, wasiOptions, cacheDirectory, debugInfo);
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
        return new WasmModuleOptions(
                fuelLimit, memoryLimitBytes, timeoutMillis, maxModuleBytes, List.copyOf(updated), wasiOptions, cacheDirectory, debugInfo);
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

    /**
     * Returns a copy of these options with one more dynamic-signature host function
     * (0 to 8 parameters, 0 to 4 return values).
     */
    public WasmModuleOptions withDynamicHostFunction(
            String module,
            String name,
            List<WasmValType> params,
            List<WasmValType> results,
            WasmDynamicHostFunction function) {
        return withHostFunction(HostFunctionBinding.ofDynamic(module, name, params, results, function));
    }

    /**
     * Returns a copy of these options with one more host-function binding for an
     * {@code (i64, i64) -> i64} guest import.
     *
     * @param module   import module name, for example {@code "env"}
     * @param name     import function name
     * @param function Java callback with signature {@code (i64, i64) -> i64}
     * @return updated options (this instance is not modified)
     * @throws NullPointerException     if any argument is {@code null}
     * @throws IllegalArgumentException if {@code module} or {@code name} is empty
     */
    public WasmModuleOptions withLongHostFunction(String module, String name, WasmHostFunctionLong function) {
        return withHostFunction(HostFunctionBinding.ofLong(module, name, function));
    }

    /**
     * Returns a copy of these options with one more host-function binding for an
     * {@code (f64, f64) -> f64} guest import.
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java callback with signature {@code (f64, f64) -> f64}
     * @return updated options (this instance is not modified)
     * @throws NullPointerException     if any argument is {@code null}
     * @throws IllegalArgumentException if {@code module} or {@code name} is empty
     */
    public WasmModuleOptions withDoubleHostFunction(String module, String name, WasmHostFunctionDouble function) {
        return withHostFunction(HostFunctionBinding.ofDouble(module, name, function));
    }

    /**
     * Returns a copy of these options with one more host-function binding for an
     * {@code (i32, i32) -> ()} guest import.
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java callback with signature {@code (i32, i32) -> void}
     * @return updated options (this instance is not modified)
     * @throws NullPointerException     if any argument is {@code null}
     * @throws IllegalArgumentException if {@code module} or {@code name} is empty
     */
    public WasmModuleOptions withVoidHostFunction(String module, String name, WasmHostFunctionVoid function) {
        return withHostFunction(HostFunctionBinding.ofVoid(module, name, function));
    }

    /**
     * Returns a copy of these options with one more memory-aware host-function binding
     * for an {@code (i32, i32) -> i32} guest import.
     *
     * <p>The callback receives a {@link WasmHostContext} to read and write the calling
     * guest's linear memory (for example to exchange strings or byte buffers).
     *
     * @param module   import module name
     * @param name     import function name
     * @param function Java callback with signature
     *                 {@code (WasmHostContext, i32, i32) -> i32}
     * @return updated options (this instance is not modified)
     * @throws NullPointerException     if any argument is {@code null}
     * @throws IllegalArgumentException if {@code module} or {@code name} is empty
     */
    public WasmModuleOptions withMemoryHostFunction(String module, String name, WasmHostFunctionWithMemory function) {
        return withHostFunction(HostFunctionBinding.ofMemory(module, name, function));
    }

    @Override
    public String toString() {
        return "WasmModuleOptions[fuelLimit=" + fuelLimit
                + ", memoryLimitBytes=" + memoryLimitBytes
                + ", timeoutMillis=" + timeoutMillis
                + ", maxModuleBytes=" + maxModuleBytes
                + ", hostFunctions=" + hostFunctions
                + ", wasiOptions=" + wasiOptions
                + ", cacheDirectory=" + cacheDirectory + "]";
    }
}
