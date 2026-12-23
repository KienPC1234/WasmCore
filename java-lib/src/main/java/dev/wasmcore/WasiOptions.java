package dev.wasmcore;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.function.Consumer;

/**
 * Immutable configuration for the minimal, sandboxed WASI Preview 1
 * ({@code wasi_snapshot_preview1}) host environment.
 *
 * <p>WASI is <strong>opt-in</strong> and disabled by default on
 * {@link WasmModuleOptions}. Enable it with
 * {@link WasmModuleOptions#withWasi(WasiOptions)}:
 * <pre>{@code
 * WasiOptions wasi = WasiOptions.defaults()
 *         .withArg("guest.wasm")
 *         .withEnv("MODE", "dev")
 *         .withCaptureOutput(true);
 * WasmModuleOptions options = WasmModuleOptions.defaults().withWasi(wasi);
 * try (WasmModule module = WasmCore.loadModule(path, options)) {
 *     module.callVoid("_start");
 *     String out = module.drainStdoutUtf8();
 * }
 * }</pre>
 *
 * <p>Filesystem and network imports are always denied ({@code EBADF} / {@code ENOSYS}).
 * {@code proc_exit(code)} never terminates the JVM; it throws {@link WasmExitException}.
 * Stdout and stderr can be captured with {@link #withCaptureOutput(boolean)
 * withCaptureOutput(true)} or streamed through callbacks. Both use the per-stream
 * limit set by {@link #withMaxOutputBytes(int)}.
 */
public final class WasiOptions {

    /** Default cap for captured stdout and stderr buffers: 64 KiB each. */
    public static final int DEFAULT_MAX_OUTPUT_BYTES = 64 * 1024;

    private static final WasiOptions DEFAULTS = new WasiOptions(
            List.of(),
            Map.of(),
            false,
            DEFAULT_MAX_OUTPUT_BYTES,
            true,
            true,
            null,
            null);

    private final List<String> args;
    private final Map<String, String> env;
    private final boolean captureOutput;
    private final int maxOutputBytes;
    private final boolean allowClock;
    private final boolean allowRandom;
    private final Consumer<String> onStdout;
    private final Consumer<String> onStderr;

    private WasiOptions(
            List<String> args,
            Map<String, String> env,
            boolean captureOutput,
            int maxOutputBytes,
            boolean allowClock,
            boolean allowRandom,
            Consumer<String> onStdout,
            Consumer<String> onStderr) {
        this.args = args;
        this.env = env;
        this.captureOutput = captureOutput;
        this.maxOutputBytes = maxOutputBytes;
        this.allowClock = allowClock;
        this.allowRandom = allowRandom;
        this.onStdout = onStdout;
        this.onStderr = onStderr;
    }

    /**
     * Returns the default WASI configuration: no args, no env, stdout/stderr discarded,
     * {@link #DEFAULT_MAX_OUTPUT_BYTES} cap if capture is later enabled, clock enabled
     * and random enabled.
     *
     * @return the shared default WASI options
     */
    public static WasiOptions defaults() {
        return DEFAULTS;
    }

    /** Returns the immutable list of command-line arguments visible via {@code args_get}. */
    public List<String> args() {
        return args;
    }

    /** Returns the immutable map of environment variables visible via {@code environ_get}. */
    public Map<String, String> env() {
        return env;
    }

    /** Returns whether stdout and stderr bytes are captured in memory instead of discarded. */
    public boolean captureOutput() {
        return captureOutput;
    }

    /**
     * Returns the byte limit for capture and callback delivery on each stream between
     * drains. {@link WasmModule#drainStdout()} and {@link WasmModule#drainStderr()}
     * each reset their stream's limits, even when capture is disabled.
     */
    public int maxOutputBytes() {
        return maxOutputBytes;
    }

    /** Returns whether {@code clock_time_get} and {@code clock_res_get} are enabled. */
    public boolean allowClock() {
        return allowClock;
    }

    /** Returns whether {@code random_get} (backed by the OS CSPRNG) is enabled. */
    public boolean allowRandom() {
        return allowRandom;
    }

    /** Returns the optional streaming callback invoked on WASI stdout writes. */
    public Optional<Consumer<String>> onStdout() {
        return Optional.ofNullable(onStdout);
    }

    /** Returns the optional streaming callback invoked on WASI stderr writes. */
    public Optional<Consumer<String>> onStderr() {
        return Optional.ofNullable(onStderr);
    }

    /**
     * Returns a copy with command-line arguments replaced by {@code args}.
     *
     * @throws NullPointerException if {@code args} or any element is {@code null}
     */
    public WasiOptions withArgs(List<String> args) {
        Objects.requireNonNull(args, "args");
        List<String> copy = new ArrayList<>(args.size());
        for (String arg : args) {
            copy.add(Objects.requireNonNull(arg, "arg element"));
        }
        return new WasiOptions(
                List.copyOf(copy), env, captureOutput, maxOutputBytes, allowClock, allowRandom, onStdout, onStderr);
    }

    /**
     * Returns a copy with one command-line argument appended.
     *
     * @throws NullPointerException if {@code arg} is {@code null}
     */
    public WasiOptions withArg(String arg) {
        Objects.requireNonNull(arg, "arg");
        List<String> copy = new ArrayList<>(args.size() + 1);
        copy.addAll(args);
        copy.add(arg);
        return new WasiOptions(
                List.copyOf(copy), env, captureOutput, maxOutputBytes, allowClock, allowRandom, onStdout, onStderr);
    }

    /**
     * Returns a copy with environment variables replaced by {@code env}.
     *
     * @throws NullPointerException     if {@code env} or any key/value is {@code null}
     * @throws IllegalArgumentException if any key is empty or contains {@code '='}
     */
    public WasiOptions withEnv(Map<String, String> env) {
        Objects.requireNonNull(env, "env");
        Map<String, String> copy = new LinkedHashMap<>(env.size());
        for (Map.Entry<String, String> entry : env.entrySet()) {
            String key = Objects.requireNonNull(entry.getKey(), "env key");
            String value = Objects.requireNonNull(entry.getValue(), "env value");
            validateEnvKey(key);
            copy.put(key, value);
        }
        return new WasiOptions(
                args,
                Collections.unmodifiableMap(copy),
                captureOutput,
                maxOutputBytes,
                allowClock,
                allowRandom,
                onStdout,
                onStderr);
    }

    /**
     * Returns a copy with one environment variable added or replaced.
     *
     * @throws NullPointerException     if {@code key} or {@code value} is {@code null}
     * @throws IllegalArgumentException if {@code key} is empty or contains {@code '='}
     */
    public WasiOptions withEnv(String key, String value) {
        Objects.requireNonNull(key, "key");
        Objects.requireNonNull(value, "value");
        validateEnvKey(key);
        Map<String, String> copy = new LinkedHashMap<>(env);
        copy.put(key, value);
        return new WasiOptions(
                args,
                Collections.unmodifiableMap(copy),
                captureOutput,
                maxOutputBytes,
                allowClock,
                allowRandom,
                onStdout,
                onStderr);
    }

    /**
     * Controls whether stdout and stderr bytes are captured into capped per-module
     * buffers (readable via {@link WasmModule#drainStdout()} and
     * {@link WasmModule#drainStderr()}) or silently discarded.
     */
    public WasiOptions withCaptureOutput(boolean captureOutput) {
        return new WasiOptions(args, env, captureOutput, maxOutputBytes, allowClock, allowRandom, onStdout, onStderr);
    }

    /**
     * Sets the {@linkplain #maxOutputBytes() byte limit between drains} for each stream.
     * Excess bytes are silently discarded while still succeeding for the guest.
     *
     * @throws IllegalArgumentException if {@code maxOutputBytes} is negative
     */
    public WasiOptions withMaxOutputBytes(int maxOutputBytes) {
        if (maxOutputBytes < 0) {
            throw new IllegalArgumentException(
                    "maxOutputBytes must not be negative, got " + maxOutputBytes);
        }
        return new WasiOptions(args, env, captureOutput, maxOutputBytes, allowClock, allowRandom, onStdout, onStderr);
    }

    /** Controls whether {@code clock_time_get} and {@code clock_res_get} are enabled. */
    public WasiOptions withAllowClock(boolean allowClock) {
        return new WasiOptions(args, env, captureOutput, maxOutputBytes, allowClock, allowRandom, onStdout, onStderr);
    }

    /** Controls whether {@code random_get} is enabled. */
    public WasiOptions withAllowRandom(boolean allowRandom) {
        return new WasiOptions(args, env, captureOutput, maxOutputBytes, allowClock, allowRandom, onStdout, onStderr);
    }

    /**
     * Registers a streaming callback invoked when the guest writes to stdout ({@code fd 1}).
     * Bytes forwarded between stdout drains are capped at {@link #maxOutputBytes()}.
     * Exceptions thrown by the callback are caught and logged without crashing the JVM.
     */
    public WasiOptions onStdout(Consumer<String> callback) {
        Objects.requireNonNull(callback, "callback");
        return new WasiOptions(args, env, captureOutput, maxOutputBytes, allowClock, allowRandom, callback, onStderr);
    }

    /**
     * Registers a streaming callback invoked when the guest writes to stderr ({@code fd 2}).
     * Bytes forwarded between stderr drains are capped at {@link #maxOutputBytes()}.
     * Exceptions thrown by the callback are caught and logged without crashing the JVM.
     */
    public WasiOptions onStderr(Consumer<String> callback) {
        Objects.requireNonNull(callback, "callback");
        return new WasiOptions(args, env, captureOutput, maxOutputBytes, allowClock, allowRandom, onStdout, callback);
    }

    private static void validateEnvKey(String key) {
        if (key.isEmpty()) {
            throw new IllegalArgumentException("env key must not be empty");
        }
        if (key.indexOf('=') >= 0) {
            throw new IllegalArgumentException("env key must not contain '=': " + key);
        }
    }

    @Override
    public String toString() {
        return "WasiOptions[args=" + args
                + ", envKeys=" + env.keySet()
                + ", captureOutput=" + captureOutput
                + ", maxOutputBytes=" + maxOutputBytes
                + ", allowClock=" + allowClock
                + ", allowRandom=" + allowRandom + "]";
    }
}
