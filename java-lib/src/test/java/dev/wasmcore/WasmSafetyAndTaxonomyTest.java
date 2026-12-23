package dev.wasmcore;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.Locale;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Tests for the safety and failure-taxonomy features: memory limits, wall-clock
 * timeouts, cooperative cancellation, typed exceptions, and the handle-lease behaviour
 * that keeps other modules usable while one module is blocked in a host function.
 */
class WasmSafetyAndTaxonomyTest {

    private static Path v1Wasm() {
        String configured = System.getProperty("wasmcore.test.wasm.v1");
        Path path = configured != null && !configured.isBlank()
                ? Path.of(configured)
                : Path.of("../example-wasm/target/wasm32-unknown-unknown/release/wasmcore_example.wasm");
        assertTrue(Files.isRegularFile(path),
                () -> "Missing example wasm at " + path.toAbsolutePath() + "; run `./gradlew test` from the repo root.");
        return path;
    }

    private static Path writeWat(Path dir, String name, String wat) throws IOException {
        Path file = dir.resolve(name);
        Files.writeString(file, wat, StandardCharsets.UTF_8);
        return file;
    }

    // ------------------------------------------------------------------
    // WAT fixtures (Wasmtime compiles WAT text directly)
    // ------------------------------------------------------------------

    private static final String MEMORY_WAT = """
            (module
              (memory (export "memory") 1)
              (func (export "grow") (param i32 i32) (result i32)
                local.get 0
                memory.grow)
              (func (export "pages") (param i32 i32) (result i32)
                memory.size)
              (func (export "add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.add))
            """;

    private static final String SPIN_WAT = """
            (module
              (func (export "spin") (param i32 i32) (result i32)
                (loop $l
                  br $l)
                i32.const 0)
              (func (export "add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.add))
            """;

    private static final String HOST_WAT_V1 = """
            (module
              (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
              (func (export "call_host_add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_add))
            """;

    private static final String HOST_WAT_V2 = """
            (module
              (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
              (func (export "call_host_add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_add
                i32.const 1000
                i32.add))
            """;

    // ------------------------------------------------------------------
    // Memory limits
    // ------------------------------------------------------------------

    @Test
    void memoryLimitStopsRunawayGrowthAndKeepsInstanceUsable(@TempDir Path tempDir) throws IOException {
        Path file = writeWat(tempDir, "memory.wat", MEMORY_WAT);

        // One 64 KiB page allowed: growing by one page must trap as OUT_OF_MEMORY.
        WasmModuleOptions onePage = WasmModuleOptions.defaults().withMemoryLimitBytes(64L * 1024);
        try (WasmModule module = WasmCore.loadModule(file, onePage)) {
            assertEquals(1, module.callInt("pages", 0, 0));

            WasmTrapException error = assertThrows(WasmTrapException.class, () -> module.callInt("grow", 1, 0));
            assertEquals(WasmTrapException.TrapKind.OUT_OF_MEMORY, error.kind());
            assertEquals("grow", error.functionName());
            assertTrue(error.getMessage().toLowerCase(Locale.ROOT).contains("memory"), error.getMessage());

            // Memory did not grow, growing by zero pages still works, and the module is usable.
            assertEquals(1, module.callInt("pages", 0, 0));
            assertEquals(1, module.callInt("grow", 0, 0));
            assertEquals(42, module.callInt("add", 10, 32));
        }

        // The default limit (256 MiB) allows the growth.
        try (WasmModule module = WasmCore.loadModule(file)) {
            assertEquals(WasmModuleOptions.DEFAULT_MEMORY_LIMIT_BYTES, module.options().memoryLimitBytes());
            assertEquals(1, module.callInt("grow", 1, 0));
            assertEquals(2, module.callInt("pages", 0, 0));
        }
    }

    @Test
    void initialMemoryAboveTheLimitFailsToLoad(@TempDir Path tempDir) throws IOException {
        Path file = writeWat(tempDir, "big-memory.wat", "(module (memory (export \"memory\") 4))");

        WasmLoadException error = assertThrows(WasmLoadException.class,
                () -> WasmCore.loadModule(file, WasmModuleOptions.defaults().withMemoryLimitBytes(64L * 1024)));
        assertTrue(error.getMessage().contains("instantiate WebAssembly module"), error.getMessage());
    }

    // ------------------------------------------------------------------
    // Wall-clock timeout
    // ------------------------------------------------------------------

    @Test
    @Timeout(30)
    void wallClockTimeoutInterruptsInfiniteLoop(@TempDir Path tempDir) throws IOException {
        Path file = writeWat(tempDir, "spin.wat", SPIN_WAT);
        // Huge fuel budget so that only the wall-clock timeout can stop the loop.
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withFuelLimit(1_000_000_000_000L)
                .withTimeout(Duration.ofMillis(150));
        assertEquals(150, options.timeoutMillis());

        try (WasmModule module = WasmCore.loadModule(file, options)) {
            long startNanos = System.nanoTime();
            WasmTimeoutException error = assertThrows(WasmTimeoutException.class,
                    () -> module.callInt("spin", 0, 0));
            Duration elapsed = Duration.ofNanos(System.nanoTime() - startNanos);

            assertEquals(WasmTrapException.TrapKind.TIMEOUT, error.kind());
            assertEquals("spin", error.functionName());
            assertEquals(150, error.timeoutMillis());
            assertTrue(error.getMessage().contains("timed out"), error.getMessage());
            assertTrue(error.getMessage().contains("150 ms"), error.getMessage());
            assertTrue(elapsed.compareTo(Duration.ofMillis(80)) >= 0, "timeout fired too early: " + elapsed);
            assertTrue(elapsed.compareTo(Duration.ofSeconds(10)) < 0, "timeout fired too late: " + elapsed);

            // The deadline is per call: normal calls work between timed-out calls.
            assertEquals(42, module.callInt("add", 10, 32));
            assertThrows(WasmTimeoutException.class, () -> module.callInt("spin", 0, 0));
            assertEquals(42, module.callInt("add", 10, 32));
        }
    }

    // ------------------------------------------------------------------
    // Cooperative cancellation
    // ------------------------------------------------------------------

    @Test
    @Timeout(30)
    void cancelStopsInFlightCallFromAnotherThread(@TempDir Path tempDir) throws Exception {
        Path file = writeWat(tempDir, "spin.wat", SPIN_WAT);
        WasmModuleOptions options = WasmModuleOptions.defaults().withFuelLimit(1_000_000_000_000L);

        try (WasmModule module = WasmCore.loadModule(file, options)) {
            // A cancel request with no call in flight is harmless: it is cleared by the next call.
            module.cancel();
            assertEquals(42, module.callInt("add", 10, 32));

            ExecutorService pool = Executors.newSingleThreadExecutor();
            try {
                Future<Integer> inFlight = pool.submit(() -> module.callInt("spin", 0, 0));
                Thread.sleep(120);
                assertFalse(inFlight.isDone(), "the infinite loop should still be running before cancel()");

                long cancelStart = System.nanoTime();
                module.cancel();
                ExecutionException thrown = assertThrows(ExecutionException.class,
                        () -> inFlight.get(10, TimeUnit.SECONDS));
                Duration cancelElapsed = Duration.ofNanos(System.nanoTime() - cancelStart);

                WasmCancelledException error = assertInstanceOf(WasmCancelledException.class, thrown.getCause());
                assertEquals(WasmTrapException.TrapKind.CANCELLED, error.kind());
                assertEquals("spin", error.functionName());
                assertTrue(error.getMessage().contains("cancelled"), error.getMessage());
                assertTrue(cancelElapsed.compareTo(Duration.ofSeconds(5)) < 0, "cancel took too long: " + cancelElapsed);

                // The module is immediately usable after a cancelled call.
                assertEquals(42, module.callInt("add", 10, 32));
            } finally {
                pool.shutdownNow();
                assertTrue(pool.awaitTermination(10, TimeUnit.SECONDS));
            }
        }
    }

    // ------------------------------------------------------------------
    // Handle-lease semantics: blocked module does not block other modules
    // ------------------------------------------------------------------

    @Test
    @Timeout(30)
    void loadAndUnloadOfOtherModulesDoNotWaitForABlockedCall(@TempDir Path tempDir) throws Exception {
        Path file = writeWat(tempDir, "hosts.wat", HOST_WAT_V1);
        CountDownLatch entered = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> {
                    entered.countDown();
                    try {
                        if (!release.await(15, TimeUnit.SECONDS)) {
                            throw new IllegalStateException("test latch timed out");
                        }
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        throw new IllegalStateException("interrupted", e);
                    }
                    return a + b;
                });

        try (WasmModule module = WasmCore.loadModule(file, options)) {
            ExecutorService pool = Executors.newSingleThreadExecutor();
            try {
                Future<Integer> blocked = pool.submit(() -> module.callInt("call_host_add", 20, 22));
                assertTrue(entered.await(10, TimeUnit.SECONDS), "the host function should have been entered");

                // While module A is blocked inside its host function, other modules can be
                // loaded, used and unloaded without waiting for it.
                long startNanos = System.nanoTime();
                try (WasmModule other = WasmCore.loadModule(v1Wasm())) {
                    assertEquals(42, other.callInt("add", 10, 32));
                }
                Duration otherOperations = Duration.ofNanos(System.nanoTime() - startNanos);
                assertTrue(otherOperations.compareTo(Duration.ofSeconds(5)) < 0,
                        "operations on other modules were blocked for " + otherOperations);
                assertFalse(blocked.isDone(), "the first call should still be blocked in its host function");

                release.countDown();
                assertEquals(42, blocked.get(10, TimeUnit.SECONDS));
            } finally {
                release.countDown();
                pool.shutdownNow();
                assertTrue(pool.awaitTermination(10, TimeUnit.SECONDS));
            }
        }
    }

    @Test
    @Timeout(30)
    void reloadWaitsForInFlightCallThenSwaps(@TempDir Path tempDir) throws Exception {
        Path file = writeWat(tempDir, "hosts-reload.wat", HOST_WAT_V1);
        CountDownLatch entered = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> {
                    entered.countDown();
                    try {
                        if (!release.await(15, TimeUnit.SECONDS)) {
                            throw new IllegalStateException("test latch timed out");
                        }
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        throw new IllegalStateException("interrupted", e);
                    }
                    return a + b;
                });

        try (WasmModule module = WasmCore.loadModule(file, options)) {
            ExecutorService pool = Executors.newFixedThreadPool(2);
            try {
                Future<Integer> inFlight = pool.submit(() -> module.callInt("call_host_add", 20, 22));
                assertTrue(entered.await(10, TimeUnit.SECONDS), "the host function should have been entered");

                // New guest code that adds 1000 after calling the host function.
                Files.writeString(file, HOST_WAT_V2, StandardCharsets.UTF_8);
                Future<Boolean> reload = pool.submit(() -> module.hotReload());
                Thread.sleep(200);

                assertFalse(reload.isDone(), "hotReload must wait for the in-flight call to finish");
                assertFalse(inFlight.isDone(), "the in-flight call is still blocked in its host function");

                release.countDown();
                assertEquals(42, inFlight.get(10, TimeUnit.SECONDS), "the in-flight call finishes on the old instance");
                assertTrue(reload.get(10, TimeUnit.SECONDS), "hotReload completes once the call has finished");
                assertEquals(1042, module.callInt("call_host_add", 20, 22),
                        "subsequent calls use the new instance and keep the host bindings");
            } finally {
                release.countDown();
                pool.shutdownNow();
                assertTrue(pool.awaitTermination(10, TimeUnit.SECONDS));
            }
        }
    }

    // ------------------------------------------------------------------
    // Typed exceptions / trap taxonomy
    // ------------------------------------------------------------------

    @Test
    void failuresAreReportedAsTypedExceptions(@TempDir Path tempDir) throws IOException {
        // Load failures.
        Path garbage = writeWat(tempDir, "garbage.wasm", "not a wasm module");
        assertThrows(WasmLoadException.class, () -> WasmCore.loadModule(garbage));
        assertThrows(WasmLoadException.class, () -> WasmCore.loadModule(tempDir.resolve("missing.wasm")));

        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            // A missing export is a plain WasmExecutionException, not a load failure or trap.
            WasmExecutionException missing = assertThrows(WasmExecutionException.class,
                    () -> module.callInt("no_such_function", 1, 2));
            assertEquals(WasmExecutionException.class, missing.getClass());
            assertFalse(missing instanceof WasmTrapException);
            assertFalse(missing instanceof WasmLoadException);

            WasmTrapException unreachable = assertThrows(WasmTrapException.class,
                    () -> module.callInt("trap_unreachable", 0, 0));
            assertEquals(WasmTrapException.class, unreachable.getClass());
            assertEquals(WasmTrapException.TrapKind.UNREACHABLE, unreachable.kind());
            assertEquals("trap_unreachable", unreachable.functionName());

            WasmFuelExhaustedException fuel = assertThrows(WasmFuelExhaustedException.class,
                    () -> module.callInt("spin_forever", 0, 0));
            assertEquals(WasmTrapException.TrapKind.FUEL_EXHAUSTED, fuel.kind());
            assertEquals(WasmModuleOptions.DEFAULT_FUEL_LIMIT, fuel.fuelLimit());
            assertEquals("spin_forever", fuel.functionName());
            assertTrue(fuel instanceof WasmTrapException, "fuel exhaustion is a kind of trap");
        }

        // Raw i32.div_s produces the dedicated INTEGER_DIVIDE_BY_ZERO kind.
        Path div = writeWat(tempDir, "div.wat", """
                (module
                  (func (export "div") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    i32.div_s))
                """);
        try (WasmModule module = WasmCore.loadModule(div)) {
            WasmTrapException trap = assertThrows(WasmTrapException.class, () -> module.callInt("div", 1, 0));
            assertEquals(WasmTrapException.TrapKind.INTEGER_DIVIDE_BY_ZERO, trap.kind());
            assertEquals("div", trap.functionName());
        }
    }

    @Test
    void hostFunctionFailuresAreReportedAsWasmHostException(@TempDir Path tempDir) throws IOException {
        Path file = writeWat(tempDir, "host-throw.wat", HOST_WAT_V1);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> {
                    throw new IllegalArgumentException("boom-" + a);
                });

        try (WasmModule module = WasmCore.loadModule(file, options)) {
            WasmHostException error = assertThrows(WasmHostException.class,
                    () -> module.callInt("call_host_add", 7, 2));
            assertEquals(WasmTrapException.TrapKind.HOST_FUNCTION, error.kind());
            assertEquals("call_host_add", error.functionName());
            assertEquals("env.host_add", error.hostFunction());
            assertTrue(error.getMessage().contains("IllegalArgumentException"), error.getMessage());
            assertTrue(error.getMessage().contains("boom-7"), error.getMessage());

            // A second call still reaches the host function with fresh arguments: the
            // instance is not poisoned by a host-function failure.
            WasmHostException again = assertThrows(WasmHostException.class,
                    () -> module.callInt("call_host_add", 1, 1));
            assertTrue(again.getMessage().contains("boom-1"), again.getMessage());
        }
    }
}
