package dev.wasmcore;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * End-to-end tests exercising the Java API, the JNI bridge and the Wasmtime runtime
 * against real {@code wasm32-unknown-unknown} binaries built from {@code example-wasm/}.
 *
 * <p>Gradle builds both example variants and passes their locations through
 * {@code wasmcore.test.wasm.v1} / {@code wasmcore.test.wasm.v2}; the fallback paths
 * let the tests run from an IDE with {@code java-lib/} as the working directory.
 */
class WasmCoreIntegrationTest {

    /** A valid WebAssembly binary that exports nothing: just the 8-byte header. */
    private static final byte[] EMPTY_WASM = {0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00};

    /** XOR key used by {@code bytes_xor} in the default (v1) build of example-wasm. */
    private static final int XOR_KEY_V1 = 0xAA;

    /** XOR key used by {@code bytes_xor} in the {@code v2} build of example-wasm. */
    private static final int XOR_KEY_V2 = 0x55;

    // ------------------------------------------------------------------
    // Test fixture helpers
    // ------------------------------------------------------------------

    private static Path exampleWasm(String property, String fallbackRelativeToJavaLib) {
        String configured = System.getProperty(property);
        Path path = configured != null && !configured.isBlank()
                ? Path.of(configured)
                : Path.of(fallbackRelativeToJavaLib);
        assertTrue(Files.isRegularFile(path),
                () -> "Missing example wasm at " + path.toAbsolutePath()
                        + ". Run `./gradlew test` from the repository root so Gradle builds example-wasm first.");
        return path;
    }

    private static Path v1Wasm() {
        return exampleWasm("wasmcore.test.wasm.v1",
                "../example-wasm/target/wasm32-unknown-unknown/release/wasmcore_example.wasm");
    }

    private static Path v2Wasm() {
        return exampleWasm("wasmcore.test.wasm.v2",
                "../example-wasm/target-v2/wasm32-unknown-unknown/release/wasmcore_example.wasm");
    }

    private static byte[] xor(int key, byte[] input) {
        byte[] output = new byte[input.length];
        for (int i = 0; i < input.length; i++) {
            output[i] = (byte) (input[i] ^ key);
        }
        return output;
    }

    private static byte[] pattern(int length) {
        byte[] data = new byte[length];
        for (int i = 0; i < length; i++) {
            data[i] = (byte) (i * 31 + 7);
        }
        return data;
    }

    // ------------------------------------------------------------------
    // 1. Native loading + calling an exported function
    // ------------------------------------------------------------------

    @Test
    void loadsNativeRuntimeAndRunsExportedAdd() {
        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            assertTrue(module.handle() > 0, "native load should return a positive handle");
            assertFalse(module.isClosed());

            assertEquals(42, module.callInt("add", 10, 32));
            assertEquals(-5, module.callInt("add", -10, 5));
            assertEquals(Integer.MIN_VALUE, module.callInt("add", Integer.MAX_VALUE, 1),
                    "guest i32 arithmetic wraps");
        }
    }

    @Test
    void modulesAreIndependentAndHandlesAreUnique() {
        try (WasmModule first = WasmCore.loadModule(v1Wasm());
             WasmModule second = WasmCore.loadModule(v2Wasm())) {
            assertNotEquals(first.handle(), second.handle());
            assertEquals(42, first.callInt("add", 10, 32), "v1 adds normally");
            assertEquals(43, second.callInt("add", 10, 32), "v2 adds one extra");
        }
    }

    @Test
    void manySequentialCallsStartFromAFreshFuelBudgetEachTime() {
        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            // Each call gets its own full budget, so thousands of calls never
            // accumulate fuel debt even after a fuel-exhausting call.
            assertThrows(WasmExecutionException.class, () -> module.callInt("spin_forever", 0, 0));
            for (int i = 0; i < 2_000; i++) {
                assertEquals(i + 1, module.callInt("add", i, 1));
            }
        }
    }

    // ------------------------------------------------------------------
    // 2. Hot reload
    // ------------------------------------------------------------------

    @Test
    void hotReloadSwapsBinaryWithoutRecreatingTheModule(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("hot.wasm");
        Files.copy(v1Wasm(), moduleFile);

        byte[] payload = "wasmcore hot reload payload".getBytes(StandardCharsets.UTF_8);

        try (WasmModule module = WasmCore.loadModule(moduleFile)) {
            long handleBefore = module.handle();
            assertEquals(42, module.callInt("add", 10, 32));
            assertArrayEquals(xor(XOR_KEY_V1, payload), module.callBytes("bytes_xor", payload));

            // Overwrite the file the module was loaded from with the v2 binary.
            Files.copy(v2Wasm(), moduleFile, StandardCopyOption.REPLACE_EXISTING);
            assertTrue(module.hotReload(), "reload should report a successful swap");

            // Same WasmModule object, same handle; new guest behaviour and fresh memory.
            assertEquals(handleBefore, module.handle());
            assertFalse(module.isClosed());
            assertEquals(43, module.callInt("add", 10, 32), "v2 behaviour after reload");
            assertArrayEquals(xor(XOR_KEY_V2, payload), module.callBytes("bytes_xor", payload),
                    "the reloaded instance must use its own memory and constants");

            // And it can be reloaded back again, repeatedly.
            Files.copy(v1Wasm(), moduleFile, StandardCopyOption.REPLACE_EXISTING);
            assertTrue(module.hotReload());
            assertEquals(42, module.callInt("add", 10, 32));
            assertArrayEquals(xor(XOR_KEY_V1, payload), module.callBytes("bytes_xor", payload));
        }
    }

    @Test
    void failedHotReloadLeavesTheRunningInstanceUntouched(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("broken-reload.wasm");
        Files.copy(v1Wasm(), moduleFile);

        try (WasmModule module = WasmCore.loadModule(moduleFile)) {
            assertEquals(42, module.callInt("add", 10, 32));

            Files.writeString(moduleFile, "this is definitely not a WebAssembly module");
            WasmExecutionException error = assertThrows(WasmExecutionException.class, module::hotReload);
            assertTrue(error.getMessage().toLowerCase(Locale.ROOT).contains("compile"),
                    () -> "unexpected message: " + error.getMessage());

            // The old instance was never replaced, so it keeps serving calls.
            assertEquals(42, module.callInt("add", 10, 32));
            assertFalse(module.isClosed());

            // A later, valid binary still reloads into the same slot.
            Files.copy(v2Wasm(), moduleFile, StandardCopyOption.REPLACE_EXISTING);
            assertTrue(module.hotReload());
            assertEquals(43, module.callInt("add", 10, 32));
        }
    }

    @Test
    void hotReloadCanSwapInAValidModuleWithDifferentExports(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("different-shape.wasm");
        Files.copy(v1Wasm(), moduleFile);

        try (WasmModule module = WasmCore.loadModule(moduleFile)) {
            assertEquals(42, module.callInt("add", 10, 32));

            // A valid module that exports nothing: the swap succeeds, the old export is gone.
            Files.write(moduleFile, EMPTY_WASM);
            assertTrue(module.hotReload());
            WasmExecutionException missing = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("add", 1, 2));
            assertTrue(missing.getMessage().contains("add"), missing.getMessage());
            assertThrows(WasmExecutionException.class, () -> module.callBytes("bytes_xor", new byte[]{1}));

            // ... and another reload restores the full example module.
            Files.copy(v2Wasm(), moduleFile, StandardCopyOption.REPLACE_EXISTING);
            assertTrue(module.hotReload());
            assertEquals(43, module.callInt("add", 10, 32));
        }
    }

    // ------------------------------------------------------------------
    // 3. Traps
    // ------------------------------------------------------------------

    @Test
    void guestTrapsThrowWasmExecutionExceptionAndTheModuleStaysUsable() {
        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            // Rust's `/` operator checks the divisor and panics on zero; with
            // panic = "abort" that becomes a wasm `unreachable` trap, which must still be
            // reported as a WasmExecutionException without disturbing the JVM.
            WasmExecutionException rustPanicTrap = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("trap_div", 42, 0));
            assertTrue(rustPanicTrap.getMessage().contains("WebAssembly trap"), rustPanicTrap.getMessage());

            WasmExecutionException unreachable = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("trap_unreachable", 0, 0));
            assertTrue(unreachable.getMessage().contains("WebAssembly trap"), unreachable.getMessage());
            assertTrue(unreachable.getMessage().contains("unreachable"), unreachable.getMessage());

            // Normal division still works before and after the traps: the JVM and the
            // Wasmtime store both survived.
            assertEquals(7, module.callInt("trap_div", 42, 6));
            assertEquals(42, module.callInt("add", 10, 32), "module must remain usable after traps");
        }
    }

    @Test
    void rawIntegerDivisionByZeroTrapsWithDivideByZero(@TempDir Path tempDir) throws IOException {
        // Wasmtime compiles WAT text directly, so this fixture exercises the raw wasm
        // `i32.div_s` instruction, which traps with "integer divide by zero" (Rust's `/`
        // operator in example-wasm would panic first and trap as `unreachable`).
        String wat = """
                (module
                  (func (export "div") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    i32.div_s)
                  (func (export "add") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    i32.add))
                """;
        Path watFile = tempDir.resolve("divide.wat");
        Files.writeString(watFile, wat, StandardCharsets.UTF_8);

        try (WasmModule module = WasmCore.loadModule(watFile)) {
            WasmExecutionException error = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("div", 42, 0));
            assertTrue(error.getMessage().contains("WebAssembly trap"), error.getMessage());
            assertTrue(error.getMessage().contains("divide by zero"), error.getMessage());

            // The store survives the trap and keeps working.
            assertEquals(7, module.callInt("div", 42, 6));
            assertEquals(42, module.callInt("add", 10, 32));
        }
    }

    // ------------------------------------------------------------------
    // 4. Fuel limit
    // ------------------------------------------------------------------

    @Test
    @Timeout(30)
    void infiniteLoopIsTerminatedByFuelLimit() {
        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            assertEquals(42, module.callInt("add", 10, 32));

            long startNanos = System.nanoTime();
            WasmExecutionException error = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("spin_forever", 0, 0),
                    "an infinite guest loop must not hang the JVM");
            Duration elapsed = Duration.ofNanos(System.nanoTime() - startNanos);

            assertTrue(error.getMessage().contains("fuel exhausted"),
                    () -> "unexpected message: " + error.getMessage());
            assertTrue(elapsed.compareTo(Duration.ofSeconds(10)) < 0,
                    () -> "fuel exhaustion should be prompt, took " + elapsed);

            // Fuel is refilled per call, so the store is immediately reusable.
            assertEquals(42, module.callInt("add", 10, 32), "module must remain usable after fuel exhaustion");
        }
    }

    // ------------------------------------------------------------------
    // Byte-buffer calls
    // ------------------------------------------------------------------

    @Test
    void callBytesCopiesLargeBuffersBothWays() {
        byte[] input = pattern(64 * 1024 + 3);

        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            byte[] output = module.callBytes("bytes_xor", input);
            assertArrayEquals(xor(XOR_KEY_V1, input), output);

            // Empty input skips the guest allocator and yields an empty array.
            assertArrayEquals(new byte[0], module.callBytes("bytes_xor", new byte[0]));

            // The host-side input array is never mutated.
            assertArrayEquals(pattern(64 * 1024 + 3), input);
        }
    }

    // ------------------------------------------------------------------
    // Unload / close semantics
    // ------------------------------------------------------------------

    @Test
    void closeUnloadsTheModuleAndIsIdempotent() {
        WasmModule module = WasmCore.loadModule(v1Wasm());
        assertEquals(42, module.callInt("add", 10, 32));
        assertFalse(module.isClosed());

        module.close();
        module.close(); // second close must not reach the native runtime again

        assertTrue(module.isClosed());
        assertThrows(IllegalStateException.class, () -> module.callInt("add", 1, 2));
        assertThrows(IllegalStateException.class, () -> module.callBytes("bytes_xor", new byte[]{1}));
        assertThrows(IllegalStateException.class, module::hotReload);
        assertThrows(IllegalStateException.class, module::handle);
    }

    @Test
    void unloadDropsOnlyTheTargetModule() {
        WasmModule first = WasmCore.loadModule(v1Wasm());
        try (WasmModule second = WasmCore.loadModule(v2Wasm())) {
            long firstHandle = first.handle();
            first.close();
            assertThrows(IllegalStateException.class, () -> first.callInt("add", 1, 2));
            assertEquals(43, second.callInt("add", 10, 32), "other modules are unaffected by unload");
            assertTrue(second.handle() > firstHandle);
        }
    }

    // ------------------------------------------------------------------
    // Error paths on load and call
    // ------------------------------------------------------------------

    @Test
    void loadFailuresAreReportedAsWasmExecutionException(@TempDir Path tempDir) throws IOException {
        Path garbage = tempDir.resolve("garbage.wasm");
        Files.writeString(garbage, "not a wasm module at all");
        WasmExecutionException compileError = assertThrows(WasmExecutionException.class,
                () -> WasmCore.loadModule(garbage));
        assertTrue(compileError.getMessage().toLowerCase(Locale.ROOT).contains("compile"),
                compileError.getMessage());

        Path missing = tempDir.resolve("missing.wasm");
        WasmExecutionException ioError = assertThrows(WasmExecutionException.class,
                () -> WasmCore.loadModule(missing));
        assertTrue(ioError.getMessage().contains("Failed to read"), ioError.getMessage());
        assertNotNull(ioError.getCause(), "I/O failure should be preserved as the cause");

        // Truncated header: magic bytes without a version.
        Path truncated = tempDir.resolve("truncated.wasm");
        Files.write(truncated, new byte[]{0x00, 0x61, 0x73, 0x6d});
        assertThrows(WasmExecutionException.class, () -> WasmCore.loadModule(truncated));
    }

    @Test
    void callFailuresAreReportedAsWasmExecutionException() {
        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            WasmExecutionException missingExport = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("no_such_function", 1, 2));
            assertTrue(missingExport.getMessage().contains("no_such_function"), missingExport.getMessage());

            // `bytes_xor` exists but has the wrong signature for callInt.
            WasmExecutionException wrongSignature = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("bytes_xor", 1, 2));
            assertTrue(wrongSignature.getMessage().contains("bytes_xor"), wrongSignature.getMessage());

            // `add` exists but is not a byte-buffer function: wrong signature for callBytes.
            WasmExecutionException wrongSignatureForBytes = assertThrows(WasmExecutionException.class,
                    () -> module.callBytes("add", new byte[]{1, 2, 3}));
            assertTrue(wrongSignatureForBytes.getMessage().contains("add"), wrongSignatureForBytes.getMessage());

            // The failed calls did not damage the module.
            assertEquals(42, module.callInt("add", 10, 32));
        }
    }

    // ------------------------------------------------------------------
    // Concurrency
    // ------------------------------------------------------------------

    @Test
    @Timeout(60)
    void modulesServeConcurrentCallsFromManyThreads() throws Exception {
        try (WasmModule v1 = WasmCore.loadModule(v1Wasm());
             WasmModule v2 = WasmCore.loadModule(v2Wasm())) {
            ExecutorService pool = Executors.newFixedThreadPool(8);
            try {
                int tasks = 400;
                List<Future<Integer>> results = new ArrayList<>(tasks);
                for (int i = 0; i < tasks; i++) {
                    WasmModule target = (i % 2 == 0) ? v1 : v2;
                    int left = i;
                    int right = i % 7;
                    results.add(pool.submit(() -> target.callInt("add", left, right)));
                }
                for (int i = 0; i < tasks; i++) {
                    int expected = i + (i % 7) + (i % 2 == 0 ? 0 : 1);
                    int actual = results.get(i).get(20, TimeUnit.SECONDS);
                    assertEquals(expected, actual, "task " + i);
                }
            } finally {
                pool.shutdownNow();
                assertTrue(pool.awaitTermination(10, TimeUnit.SECONDS));
            }
        }
    }

    // ------------------------------------------------------------------
    // Typed calls and export introspection
    // ------------------------------------------------------------------

    @Test
    void typedCallsLongAndDoubleAndHasExport() {
        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            assertEquals(1_000_000_000_000_000_000L,
                    module.callLong("mul_i64", 1_000_000_000L, 1_000_000_000L));
            assertEquals(-42L, module.callLong("mul_i64", 6L, -7L));
            assertEquals(3.5, module.callDouble("mid_f64", 2.0, 5.0));
            assertEquals(0.0, module.callDouble("mid_f64", -1.0, 1.0));

            // Wrong signatures are reported with the expected signature.
            WasmExecutionException wrongInt = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("mul_i64", 1, 2));
            assertTrue(wrongInt.getMessage().contains("mul_i64"), wrongInt.getMessage());
            WasmExecutionException wrongLong = assertThrows(WasmExecutionException.class,
                    () -> module.callLong("add", 1L, 2L));
            assertTrue(wrongLong.getMessage().contains("(i64, i64) -> i64"), wrongLong.getMessage());
            assertThrows(WasmExecutionException.class, () -> module.callDouble("add", 1.0, 2.0));

            assertTrue(module.hasExport("add"));
            assertTrue(module.hasExport("mul_i64"));
            assertTrue(module.hasExport("mid_f64"));
            assertTrue(module.hasExport("memory"));
            assertFalse(module.hasExport("does_not_exist"));
        }
    }

    @Test
    void hasExportTracksHotReloadedExports(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("exports-change.wasm");
        Files.copy(v1Wasm(), moduleFile);

        try (WasmModule module = WasmCore.loadModule(moduleFile)) {
            assertTrue(module.hasExport("add"));
            assertTrue(module.hasExport("bytes_xor"));

            // A valid module with no exports at all.
            Files.write(moduleFile, EMPTY_WASM);
            assertTrue(module.hotReload());
            assertFalse(module.hasExport("add"));
            assertFalse(module.hasExport("bytes_xor"));
            assertFalse(module.hasExport("memory"));

            Files.copy(v2Wasm(), moduleFile, StandardCopyOption.REPLACE_EXISTING);
            assertTrue(module.hotReload());
            assertTrue(module.hasExport("add"));
        }
    }

    // ------------------------------------------------------------------
    // Per-module options: fuel budget
    // ------------------------------------------------------------------

    @Test
    void customFuelLimitIsAppliedPerModuleAndReported() {
        WasmModuleOptions smallBudget = WasmModuleOptions.defaults().withFuelLimit(5_000);
        try (WasmModule limited = WasmCore.loadModule(v1Wasm(), smallBudget)) {
            assertSame(smallBudget, limited.options());
            assertEquals(5_000, limited.options().fuelLimit());

            // A short loop fits in 5,000 fuel units.
            assertEquals(10, limited.callInt("count_loop", 10, 0));

            // A 100,000-iteration loop does not; the error names the configured limit.
            WasmExecutionException exhausted = assertThrows(WasmExecutionException.class,
                    () -> limited.callInt("count_loop", 100_000, 0));
            assertTrue(exhausted.getMessage().contains("fuel exhausted"), exhausted.getMessage());
            assertTrue(exhausted.getMessage().contains("limit of 5000 units"), exhausted.getMessage());

            // The budget is refilled for every call, so normal calls still work.
            assertEquals(42, limited.callInt("add", 10, 32));
        }

        try (WasmModule defaults = WasmCore.loadModule(v1Wasm())) {
            assertEquals(WasmModuleOptions.DEFAULT_FUEL_LIMIT, defaults.options().fuelLimit());
            assertEquals(100_000, defaults.callInt("count_loop", 100_000, 0),
                    "the default budget must be large enough for a 100k-iteration loop");
        }
    }

    // ------------------------------------------------------------------
    // Host functions (Java callbacks imported by the guest)
    // ------------------------------------------------------------------

    private static final String HOST_WAT_V1 = """
            (module
              (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
              (import "env" "host_mul" (func $host_mul (param i32 i32) (result i32)))
              (func (export "call_host_add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_add)
              (func (export "call_host_mul") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_mul)
              (func (export "add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.add))
            """;

    private static final String HOST_WAT_V2 = """
            (module
              (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
              (import "env" "host_mul" (func $host_mul (param i32 i32) (result i32)))
              (func (export "call_host_add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_add
                i32.const 1000
                i32.add)
              (func (export "call_host_mul") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_mul))
            """;

    @Test
    void hostFunctionsBridgeGuestCallsToJava(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("hosts.wasm");
        Files.writeString(moduleFile, HOST_WAT_V1, StandardCharsets.UTF_8);

        List<String> calls = Collections.synchronizedList(new ArrayList<>());
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> {
                    calls.add("add:" + a + ":" + b);
                    return a + b;
                })
                .withHostFunction(HostFunctionBinding.of("env", "host_mul", (a, b) -> a * b));

        try (WasmModule module = WasmCore.loadModule(moduleFile, options)) {
            assertEquals(2, module.options().hostFunctions().size());
            assertTrue(module.hasExport("call_host_add"));
            assertFalse(module.hasExport("host_add"), "imports are not exports");

            assertEquals(42, module.callInt("call_host_add", 20, 22));
            assertEquals(42, module.callInt("call_host_mul", 6, 7));
            assertEquals(List.of("add:20:22"), List.copyOf(calls));

            // Hot reload re-applies the configured host functions and picks up new guest code.
            Files.writeString(moduleFile, HOST_WAT_V2, StandardCharsets.UTF_8);
            assertTrue(module.hotReload());
            assertEquals(1042, module.callInt("call_host_add", 20, 22));
            assertEquals(20, module.callInt("call_host_mul", 4, 5));
            assertEquals(List.of("add:20:22", "add:20:22"), List.copyOf(calls));
        }
    }

    @Test
    void hostFunctionExceptionsSurfaceAsWasmExecutionException(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("hosts-throw.wasm");
        Files.writeString(moduleFile, HOST_WAT_V1, StandardCharsets.UTF_8);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> {
                    throw new IllegalStateException("java callback boom " + (a + b));
                })
                .withHostFunction("env", "host_mul", (a, b) -> a * b);

        try (WasmModule module = WasmCore.loadModule(moduleFile, options)) {
            WasmExecutionException error = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("call_host_add", 1, 2));
            assertTrue(error.getMessage().contains("host_add"), error.getMessage());
            assertTrue(error.getMessage().contains("IllegalStateException"), error.getMessage());
            assertTrue(error.getMessage().contains("java callback boom 3"), error.getMessage());

            // The failed guest call did not corrupt the module: other host calls still work.
            assertEquals(20, module.callInt("call_host_mul", 4, 5));
        }
    }

    @Test
    void moduleImportsRequireMatchingHostBindings(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("needs-hosts.wasm");
        Files.writeString(moduleFile, HOST_WAT_V1, StandardCharsets.UTF_8);

        // No host functions at all: instantiation fails with a clear error naming the import.
        WasmExecutionException missing = assertThrows(WasmExecutionException.class,
                () -> WasmCore.loadModule(moduleFile));
        assertTrue(missing.getMessage().contains("instantiate"), missing.getMessage());
        assertTrue(missing.getMessage().contains("host_add"), missing.getMessage());

        // Only one of the two imports is provided: still fails, naming the missing one.
        WasmModuleOptions partial = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> a + b);
        WasmExecutionException partialError = assertThrows(WasmExecutionException.class,
                () -> WasmCore.loadModule(moduleFile, partial));
        assertTrue(partialError.getMessage().contains("host_mul"), partialError.getMessage());
    }

    @Test
    @Timeout(30)
    void hostFunctionCanCallAnotherModuleButNotTheSameOne(@TempDir Path tempDir) throws IOException {
        Path moduleFile = tempDir.resolve("hosts-callback.wasm");
        Files.writeString(moduleFile, HOST_WAT_V1, StandardCharsets.UTF_8);

        try (WasmModule other = WasmCore.loadModule(v1Wasm())) {
            AtomicReference<WasmModule> self = new AtomicReference<>();
            WasmModuleOptions options = WasmModuleOptions.defaults()
                    .withHostFunction("env", "host_add", (a, b) -> {
                        if (a == -1) {
                            // Re-entrant call into the module currently executing on this thread.
                            return self.get().callInt("add", b, 1);
                        }
                        // Calling a *different* module from a host function is supported.
                        return other.callInt("add", a, b);
                    })
                    .withHostFunction("env", "host_mul", (a, b) -> a * b);

            try (WasmModule module = WasmCore.loadModule(moduleFile, options)) {
                self.set(module);

                assertEquals(42, module.callInt("call_host_add", 10, 32),
                        "a host function may call into another module");

                WasmExecutionException reentrant = assertThrows(WasmExecutionException.class,
                        () -> module.callInt("call_host_add", -1, 5));
                assertTrue(reentrant.getMessage().contains("Re-entrant"), reentrant.getMessage());

                // No deadlock and no poisoning: the module still works afterwards.
                assertEquals(99, module.callInt("add", 40, 59));
                assertEquals(42, module.callInt("call_host_add", 10, 32));
            }
        }
    }

    // ------------------------------------------------------------------
    // Direct ByteBuffer bulk calls
    // ------------------------------------------------------------------

    @Test
    void directByteBuffersRoundTripBulkDataWithoutArrayCopies() {
        byte[] payload = pattern(32 * 1024 + 7);

        // Input: position 8, limit 8 + payload.length (only the remaining bytes matter).
        ByteBuffer input = ByteBuffer.allocateDirect(payload.length + 8);
        input.position(8);
        input.put(payload);
        input.position(8);
        input.limit(8 + payload.length);

        // Output: position 4, so the result must be written at offset 4.
        ByteBuffer output = ByteBuffer.allocateDirect(payload.length + 16);
        output.position(4);

        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            int written = module.callBytes("bytes_xor", input, output);

            assertEquals(payload.length, written);
            assertEquals(4 + payload.length, output.position(), "output position advances by the bytes written");
            assertEquals(8, input.position(), "input position is never modified");
            assertEquals(8 + payload.length, input.limit(), "input limit is never modified");

            byte[] actual = new byte[written];
            ByteBuffer outputView = output.duplicate();
            outputView.position(4).limit(4 + written);
            outputView.get(actual);
            assertArrayEquals(xor(XOR_KEY_V1, payload), actual);

            // A read-only direct buffer is accepted as input.
            ByteBuffer readOnlySource = ByteBuffer.allocateDirect(payload.length);
            readOnlySource.put(payload).flip();
            ByteBuffer readOnlyInput = readOnlySource.asReadOnlyBuffer();
            ByteBuffer readOnlyResult = ByteBuffer.allocateDirect(payload.length);
            assertEquals(payload.length, module.callBytes("bytes_xor", readOnlyInput, readOnlyResult));
            byte[] actualFromReadOnly = new byte[payload.length];
            readOnlyResult.flip();
            readOnlyResult.get(actualFromReadOnly);
            assertArrayEquals(xor(XOR_KEY_V1, payload), actualFromReadOnly);

            // Zero-capacity direct buffers work for empty input/output.
            assertEquals(0, module.callBytes("bytes_xor",
                    ByteBuffer.allocateDirect(0), ByteBuffer.allocateDirect(0)));

            // The same direct buffer can be used for input and output (overlapping regions).
            byte[] inPlace = pattern(64);
            ByteBuffer both = ByteBuffer.allocateDirect(inPlace.length);
            both.put(inPlace);
            both.position(0);
            assertEquals(inPlace.length, module.callBytes("bytes_xor", both, both));
            byte[] inPlaceResult = new byte[inPlace.length];
            both.position(0);
            both.get(inPlaceResult);
            assertArrayEquals(xor(XOR_KEY_V1, inPlace), inPlaceResult,
                    "overlapping input/output must be staged safely");

            // Output too small: exception, output position unchanged, module still usable.
            ByteBuffer tooSmall = ByteBuffer.allocateDirect(8);
            WasmExecutionException error = assertThrows(WasmExecutionException.class,
                    () -> module.callBytes("bytes_xor", input, tooSmall));
            assertTrue(error.getMessage().contains("too small"), error.getMessage());
            assertEquals(0, tooSmall.position(), "a failed call must not advance the output position");
            assertEquals(42, module.callInt("add", 10, 32));

            // Heap buffers and read-only outputs are rejected by argument validation.
            assertThrows(IllegalArgumentException.class,
                    () -> module.callBytes("bytes_xor", ByteBuffer.wrap(payload), output));
            assertThrows(IllegalArgumentException.class,
                    () -> module.callBytes("bytes_xor", input, ByteBuffer.allocate(payload.length)));
            assertThrows(IllegalArgumentException.class,
                    () -> module.callBytes("bytes_xor", input, output.asReadOnlyBuffer()));

            // Signature errors are reported the same way as for the byte[] overload.
            WasmExecutionException wrongSignature = assertThrows(WasmExecutionException.class,
                    () -> module.callBytes("add", input, output));
            assertTrue(wrongSignature.getMessage().contains("add"), wrongSignature.getMessage());
        }
    }
}
