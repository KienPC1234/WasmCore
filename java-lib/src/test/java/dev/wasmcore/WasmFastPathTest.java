package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WasmFastPathTest {
    private static final String FUNCTIONS = """
            (module
              (memory (export "memory") 1)
              (func (export "wasmcore_alloc") (param i32) (result i32) i32.const 64)
              (func (export "echo") (param i32 i32) (result i64)
                local.get 0 i64.extend_i32_u i64.const 32 i64.shl
                local.get 1 i64.extend_i32_u i64.or)
              (func (export "empty") (param i32 i32) (result i64) i64.const -4294967296)
              (func (export "void"))
              (func (export "i0") (result i32) i32.const 42)
              (func (export "i1") (param i32) (result i32) local.get 0)
              (func (export "i2") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add)
              (func (export "l0") (result i64) i64.const 4294967297)
              (func (export "l1") (param i64) (result i64) local.get 0)
              (func (export "l2") (param i64 i64) (result i64) local.get 0 local.get 1 i64.add)
              (func (export "d0") (result f64) f64.const 2.5)
              (func (export "d1") (param f64) (result f64) local.get 0)
              (func (export "d2") (param f64 f64) (result f64) local.get 0 local.get 1 f64.mul))
            """;

    private static final String HOST = """
            (module
              (import "env" "gate" (func $gate (param i32 i32) (result i32)))
              (func (export "run") (param i32 i32) (result i32)
                local.get 0 local.get 1 call $gate)
              (func (export "spin") (param i32 i32) (result i32)
                local.get 0 local.get 1 call $gate drop
                (loop $forever br $forever) unreachable))
            """;

    private static byte[] wat(String source) {
        return source.getBytes(StandardCharsets.UTF_8);
    }

    @Test
    void resolvedPrimitivesValidateSignaturesAndInvalidateAfterReload() {
        WasmModuleOptions fast = WasmModuleOptions.defaults().withUnlimitedFuel();
        try (CompiledModule compiled = WasmCore.compileModule(wat(FUNCTIONS));
             WasmModule standard = compiled.newInstance();
             WasmModule module = compiled.newInstance(fast);
             WasmModule secondFast = compiled.newInstance(fast)) {
            assertEquals(42, standard.resolveFunction("i0").callInt());
            assertTrue(standard.lastConsumedFuel() > 0);
            assertEquals(42, secondFast.resolveFunction("i0").callInt());
            module.resolveFunction("void").callVoid();
            WasmFunction int0 = module.resolveFunction("i0");
            assertEquals(42, int0.callInt());
            assertEquals(-7, module.resolveFunction("i1").callInt(-7));
            assertEquals(42, module.resolveFunction("i2").callInt(40, 2));
            assertEquals(4294967297L, module.resolveFunction("l0").callLong());
            assertEquals(Long.MIN_VALUE, module.resolveFunction("l1").callLong(Long.MIN_VALUE));
            assertEquals(4294967297L, module.resolveFunction("l2").callLong(4294967295L, 2));
            assertEquals(2.5, module.resolveFunction("d0").callDouble());
            assertEquals(-1.25, module.resolveFunction("d1").callDouble(-1.25));
            assertEquals(5.0, module.resolveFunction("d2").callDouble(2.5, 2.0));
            assertEquals(0, module.lastConsumedFuel());
            assertThrows(WasmExecutionException.class, int0::callLong);
            assertThrows(WasmExecutionException.class, () -> module.resolveFunction("absent"));
            assertThrows(WasmLoadException.class, () -> module.hotReload(wat("invalid")));
            assertEquals(42, int0.callInt());

            assertTrue(module.hotReload(wat(FUNCTIONS.replace("i32.const 42", "i32.const 99"))));
            assertEquals(99, module.resolveFunction("i0").callInt());
            assertTrue(assertThrows(WasmExecutionException.class, int0::callInt)
                    .getMessage().contains("stale resolved function"));
            assertEquals(0, module.lastConsumedFuel());
            assertEquals(42, secondFast.resolveFunction("i0").callInt());
        }
    }

    @Test
    void byteTransfersHandleOverlappingAndEmptyRegions() {
        try (WasmModule module = WasmCore.loadModule(wat(FUNCTIONS))) {
            WasmFunction echo = module.resolveFunction("echo");
            WasmFunction empty = module.resolveFunction("empty");
            byte[] bytes = {0, 1, -128, -1};
            assertArrayEquals(bytes, module.callBytes("echo", bytes));
            assertArrayEquals(bytes, echo.callBytes(bytes));
            assertArrayEquals(new byte[0], echo.callBytes(new byte[0]));
            assertArrayEquals(new byte[0], empty.callBytes(bytes));

            ByteBuffer backing = ByteBuffer.allocateDirect(8);
            backing.position(1);
            backing.put(bytes);
            ByteBuffer input = backing.duplicate().position(1).limit(5);
            ByteBuffer output = backing.duplicate().position(2).limit(6);
            assertEquals(bytes.length, echo.callBytes(input, output));
            assertEquals(1, input.position());
            assertEquals(6, output.position());
            byte[] actual = new byte[bytes.length];
            backing.position(2).get(actual);
            assertArrayEquals(bytes, actual);

            backing.position(2).limit(6);
            assertEquals(bytes.length, module.callBytes("echo", backing, backing));
            assertEquals(6, backing.position());
            ByteBuffer zero = ByteBuffer.allocateDirect(0);
            assertEquals(0, module.callBytes("echo", zero, zero));
            assertEquals(0, echo.callBytes(zero, zero));
            assertEquals(0, empty.callBytes(input, zero));
            assertThrows(WasmExecutionException.class,
                    () -> echo.callBytes(input, ByteBuffer.allocateDirect(1)));
            assertThrows(IllegalArgumentException.class,
                    () -> echo.callBytes(input, backing.asReadOnlyBuffer()));

            assertTrue(module.hotReload(wat(FUNCTIONS)));
            assertArrayEquals(bytes, module.resolveFunction("echo").callBytes(bytes));
            assertThrows(WasmExecutionException.class, () -> echo.callBytes(bytes));
            assertThrows(WasmExecutionException.class, () -> echo.callBytes(zero, zero));
        }
    }

    @Test
    void unlimitedResolvedCallStillTimesOut() {
        WasmModuleOptions options = WasmModuleOptions.defaults().withUnlimitedFuel().withTimeoutMillis(100)
                .withHostFunction("env", "gate", Integer::sum);
        try (WasmModule module = WasmCore.loadModule(wat(HOST), options)) {
            WasmFunction spin = module.resolveFunction("spin");
            WasmTimeoutException timeout = assertThrows(WasmTimeoutException.class, () -> spin.callInt(0, 0));
            assertEquals("spin", timeout.functionName());
            assertEquals(100, timeout.timeoutMillis());
            assertEquals(42, module.resolveFunction("run").callInt(40, 2));
            assertEquals(0, module.lastConsumedFuel());
        }
    }

    @Test
    void unlimitedResolvedCallCanBeCancelled() throws Exception {
        CountDownLatch entered = new CountDownLatch(1);
        WasmModuleOptions options = WasmModuleOptions.defaults().withUnlimitedFuel().withTimeoutMillis(5000)
                .withHostFunction("env", "gate", (a, b) -> {
                    entered.countDown();
                    return a + b;
                });
        try (WasmModule module = WasmCore.loadModule(wat(HOST), options);
             var worker = Executors.newSingleThreadExecutor()) {
            WasmFunction spin = module.resolveFunction("spin");
            var running = worker.submit(() -> spin.callInt(0, 0));
            assertTrue(entered.await(5, TimeUnit.SECONDS));
            module.cancel();
            ExecutionException error = assertThrows(ExecutionException.class, () -> running.get(3, TimeUnit.SECONDS));
            assertEquals("spin", assertInstanceOf(WasmCancelledException.class, error.getCause()).functionName());
            assertEquals(42, module.resolveFunction("run").callInt(40, 2));
        }
    }

    @Test
    void independentInstancesRunGuestCallsConcurrently() throws Exception {
        CountDownLatch entered = new CountDownLatch(2);
        WasmModuleOptions options = WasmModuleOptions.defaults().withUnlimitedFuel()
                .withHostFunction("env", "gate", (a, b) -> {
                    entered.countDown();
                    try {
                        if (!entered.await(5, TimeUnit.SECONDS)) {
                            throw new IllegalStateException("the other instance did not enter its host callback");
                        }
                        return a + b;
                    } catch (InterruptedException error) {
                        Thread.currentThread().interrupt();
                        throw new IllegalStateException(error);
                    }
                });
        try (CompiledModule compiled = WasmCore.compileModule(wat(HOST));
             WasmModule first = compiled.newInstance(options);
             WasmModule second = compiled.newInstance(options);
             var workers = Executors.newFixedThreadPool(2)) {
            WasmFunction firstRun = first.resolveFunction("run");
            WasmFunction secondRun = second.resolveFunction("run");
            var firstCall = workers.submit(() -> firstRun.callInt(20, 22));
            var secondCall = workers.submit(() -> secondRun.callInt(10, 11));
            assertEquals(42, firstCall.get(10, TimeUnit.SECONDS));
            assertEquals(21, secondCall.get(10, TimeUnit.SECONDS));
        }
    }

    @Test
    void resolvedCallsKeepReentrantProtection() {
        WasmFunction[] running = new WasmFunction[1];
        WasmModuleOptions options = WasmModuleOptions.defaults().withHostFunction(
                "env", "gate", (a, b) -> running[0].callInt(a, b));
        try (WasmModule module = WasmCore.loadModule(wat(HOST), options)) {
            running[0] = module.resolveFunction("run");
            WasmHostException failure = assertThrows(WasmHostException.class, () -> running[0].callInt(1, 2));
            assertTrue(failure.getMessage().contains("Re-entrant"));
        }
        assertThrows(IllegalStateException.class, () -> running[0].callInt(1, 2));
    }
}
