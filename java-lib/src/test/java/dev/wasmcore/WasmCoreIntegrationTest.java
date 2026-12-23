package dev.wasmcore;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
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
}
