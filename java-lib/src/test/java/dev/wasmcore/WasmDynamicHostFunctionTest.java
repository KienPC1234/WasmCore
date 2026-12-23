package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WasmDynamicHostFunctionTest {

    private static byte[] wat(String text) {
        return text.getBytes(StandardCharsets.UTF_8);
    }

    @Test
    void zeroArgVoidDynamicHostFunctionWorks() {
        AtomicInteger calls = new AtomicInteger();
        byte[] moduleBytes = wat("""
                (module
                  (import "mc" "tick" (func $tick))
                  (func (export "run")
                    call $tick))
                """);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withDynamicHostFunction(
                        "mc", "tick",
                        List.of(), List.of(),
                        (ctx, args) -> {
                            assertEquals(0, args.length);
                            calls.incrementAndGet();
                            return null;
                        });

        try (WasmModule module = WasmCore.loadModule(moduleBytes, options)) {
            module.callVoid("run");
            module.callVoid("run");
            assertEquals(2, calls.get());
        }
    }

    @Test
    void fourArgSetBlockStyleDynamicHostFunctionWorks() {
        List<String> log = new ArrayList<>();
        byte[] moduleBytes = wat("""
                (module
                  (import "mc" "set_block" (func $set_block (param i32 i32 i32 i32) (result i32)))
                  (func (export "place") (param i32 i32 i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    local.get 2
                    local.get 3
                    call $set_block))
                """);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withDynamicHostFunction(
                        "mc", "set_block",
                        List.of(WasmValType.I32, WasmValType.I32, WasmValType.I32, WasmValType.I32),
                        List.of(WasmValType.I32),
                        (ctx, args) -> {
                            int x = (Integer) args[0];
                            int y = (Integer) args[1];
                            int z = (Integer) args[2];
                            int id = (Integer) args[3];
                            log.add(x + "," + y + "," + z + "=" + id);
                            return new Object[]{1};
                        });

        try (WasmModule module = WasmCore.loadModule(moduleBytes, options)) {
            Object[] res = module.call("place", 10, 64, -5, 42);
            assertArrayEquals(new Object[]{1}, res);
            assertEquals(List.of("10,64,-5=42"), log);
        }
    }

    @Test
    void mixedNumericTypesAndMultiValueReturnWork() {
        byte[] mixedBytes = wat("""
                (module
                  (import "math" "mix" (func $mix (param i32 f32 f64 i64) (result f32)))
                  (func (export "run_mix") (param i32 f32 f64 i64) (result f32)
                    local.get 0
                    local.get 1
                    local.get 2
                    local.get 3
                    call $mix))
                """);
        WasmModuleOptions mixedOptions = WasmModuleOptions.defaults()
                .withDynamicHostFunction(
                        "math", "mix",
                        List.of(WasmValType.I32, WasmValType.F32, WasmValType.F64, WasmValType.I64),
                        List.of(WasmValType.F32),
                        (ctx, args) -> {
                            int i = (Integer) args[0];
                            float f = (Float) args[1];
                            double d = (Double) args[2];
                            long l = (Long) args[3];
                            float sum = (float) (i + f + d + l);
                            return new Object[]{sum};
                        });

        try (WasmModule module = WasmCore.loadModule(mixedBytes, mixedOptions)) {
            Object[] res = module.call("run_mix", 1, 2.5f, 3.25d, 4L);
            assertEquals(1, res.length);
            assertEquals(10.75f, (Float) res[0], 1e-6f);
        }

        byte[] multiBytes = wat("""
                (module
                  (import "mc" "stats" (func $stats (param i32 i32) (result i32 i64 f32 f64)))
                  (func (export "get_stats") (param i32 i32) (result i32 i64 f32 f64)
                    local.get 0
                    local.get 1
                    call $stats))
                """);
        WasmModuleOptions multiOptions = WasmModuleOptions.defaults()
                .withDynamicHostFunction(
                        "mc", "stats",
                        List.of(WasmValType.I32, WasmValType.I32),
                        List.of(WasmValType.I32, WasmValType.I64, WasmValType.F32, WasmValType.F64),
                        (ctx, args) -> {
                            int a = (Integer) args[0];
                            int b = (Integer) args[1];
                            return new Object[]{a + b, (long) a * b, (float) a / 2.0f, b * 1.5d};
                        });

        try (WasmModule module = WasmCore.loadModule(multiBytes, multiOptions)) {
            Object[] res = module.call("get_stats", 5, 4);
            assertEquals(4, res.length);
            assertEquals(9, res[0]);
            assertEquals(20L, res[1]);
            assertEquals(2.5f, (Float) res[2], 1e-6f);
            assertEquals(6.0d, (Double) res[3], 1e-9d);
        }
    }

    @Test
    void dynamicHostFunctionCanReadAndWriteGuestMemory() {
        byte[] bytes = wat("""
                (module
                  (import "env" "echo" (func $echo (param i32 i32 i32) (result i32)))
                  (memory (export "memory") 1)
                  (func (export "run") (param i32 i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    local.get 2
                    call $echo))
                """);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withDynamicHostFunction(
                        "env", "echo",
                        List.of(WasmValType.I32, WasmValType.I32, WasmValType.I32),
                        List.of(WasmValType.I32),
                        (ctx, args) -> {
                            int inPtr = (Integer) args[0];
                            int inLen = (Integer) args[1];
                            int outPtr = (Integer) args[2];
                            String text = ctx.readString(inPtr, inLen);
                            String reply = "ok:" + text;
                            ctx.writeString(outPtr, reply);
                            return new Object[]{reply.getBytes(StandardCharsets.UTF_8).length};
                        });

        try (WasmModule module = WasmCore.loadModule(bytes, options)) {
            byte[] input = "neoforge".getBytes(StandardCharsets.UTF_8);
            module.writeMemory(64, input);
            Object[] res = module.call("run", 64, input.length, 256);
            int outLen = (Integer) res[0];
            assertEquals("ok:neoforge", new String(module.readMemory(256, outLen), StandardCharsets.UTF_8));
        }
    }

    @Test
    void dynamicHostFunctionExceptionsBecomeWasmHostException() {
        byte[] bytes = wat("""
                (module
                  (import "env" "boom" (func $boom (param i32) (result i32)))
                  (func (export "call_boom") (param i32) (result i32)
                    local.get 0
                    call $boom))
                """);
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withDynamicHostFunction(
                        "env", "boom",
                        List.of(WasmValType.I32),
                        List.of(WasmValType.I32),
                        (ctx, args) -> {
                            int v = (Integer) args[0];
                            if (v < 0) {
                                throw new IllegalStateException("negative value: " + v);
                            }
                            return new Object[]{v * 2};
                        });

        try (WasmModule module = WasmCore.loadModule(bytes, options)) {
            WasmHostException ex = assertThrows(WasmHostException.class, () -> module.callInt("call_boom", -3));
            assertEquals("env.boom", ex.hostFunction());
            assertTrue(ex.getMessage().contains("negative value: -3"), ex.getMessage());
            // Module stays usable afterwards.
            assertEquals(14, module.callInt("call_boom", 7));
        }
    }

    @Test
    void dynamicHostFunctionValidationRejectsExcessArityAndNulls() {
        List<WasmValType> nine = List.of(
                WasmValType.I32, WasmValType.I32, WasmValType.I32, WasmValType.I32,
                WasmValType.I32, WasmValType.I32, WasmValType.I32, WasmValType.I32,
                WasmValType.I32);
        List<WasmValType> five = List.of(
                WasmValType.I32, WasmValType.I32, WasmValType.I32, WasmValType.I32, WasmValType.I32);
        assertThrows(IllegalArgumentException.class, () ->
                HostFunctionBinding.ofDynamic("m", "f", nine, List.of(), (ctx, args) -> null));
        assertThrows(IllegalArgumentException.class, () ->
                HostFunctionBinding.ofDynamic("m", "f", List.of(), five, (ctx, args) -> new Object[0]));
        assertThrows(NullPointerException.class, () ->
                HostFunctionBinding.ofDynamic("m", "f", null, List.of(), (ctx, args) -> null));
    }
}
