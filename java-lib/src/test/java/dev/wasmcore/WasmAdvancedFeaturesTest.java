package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Tests for the advanced host-callback kinds (i64, f64, void and memory-aware),
 * the generic {@code call} API with mixed types and multi-value results, 0/1-argument
 * long/double calls and export/import introspection.
 */
class WasmAdvancedFeaturesTest {

    private static byte[] utf8(String text) {
        return text.getBytes(StandardCharsets.UTF_8);
    }

    // ------------------------------------------------------------------
    // Host function kinds
    // ------------------------------------------------------------------

    private static final String ALL_HOSTS_WAT = """
            (module
              (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
              (import "env" "host_mul64" (func $host_mul64 (param i64 i64) (result i64)))
              (import "env" "host_mix" (func $host_mix (param f64 f64) (result f64)))
              (import "env" "host_note" (func $host_note (param i32 i32)))
              (import "env" "host_log" (func $host_log (param i32 i32) (result i32)))
              (memory (export "memory") 1)
              (func (export "call_add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_add)
              (func (export "call_mul64") (param i64 i64) (result i64)
                local.get 0
                local.get 1
                call $host_mul64)
              (func (export "call_mix") (param f64 f64) (result f64)
                local.get 0
                local.get 1
                call $host_mix)
              (func (export "call_note") (param i32 i32)
                local.get 0
                local.get 1
                call $host_note)
              (func (export "call_log") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                call $host_log)
              (func (export "read_byte") (param i32 i32) (result i32)
                local.get 0
                i32.load8_u))
            """;

    @Test
    void hostFunctionsSupportAllSignaturesAndMemoryAccess() {
        List<String> notes = Collections.synchronizedList(new ArrayList<>());
        List<String> logged = Collections.synchronizedList(new ArrayList<>());
        AtomicReference<WasmHostContext> lastContext = new AtomicReference<>();
        List<Integer> contextMemorySizes = Collections.synchronizedList(new ArrayList<>());

        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> a + b)
                .withLongHostFunction("env", "host_mul64", (a, b) -> a * b)
                .withDoubleHostFunction("env", "host_mix", (a, b) -> (a + b) * 0.5)
                .withVoidHostFunction("env", "host_note", (a, b) -> notes.add(a + ":" + b))
                .withMemoryHostFunction("env", "host_log", (memory, ptr, len) -> {
                    lastContext.set(memory);
                    contextMemorySizes.add((int) memory.memorySizeBytes());
                    String text = memory.readString(ptr, len);
                    logged.add(text);
                    memory.writeString(1024, "reply:" + text);
                    return text.length();
                });
        assertEquals(5, options.hostFunctions().size());

        try (WasmModule module = WasmCore.loadModule(utf8(ALL_HOSTS_WAT), options)) {
            // Every callback signature is dispatched to the matching Java interface.
            assertEquals(42, module.callInt("call_add", 20, 22));
            assertEquals(42L, module.callLong("call_mul64", 6L, 7L));
            assertEquals(-1_000_000_000_000L, module.callLong("call_mul64", 1_000_000L, -1_000_000L));
            assertEquals(3.5, module.callDouble("call_mix", 2.0, 5.0));

            // (i32, i32) -> () through the generic call API (void functions return an empty array).
            assertArrayEquals(new Object[0], module.call("call_note", 7, 8));
            assertArrayEquals(new Object[0], module.call("call_note", 1, 2));
            assertEquals(List.of("7:8", "1:2"), List.copyOf(notes));

            // Memory-aware callback: reads a string from guest memory and writes a reply back.
            module.writeMemory(200, utf8("hello wasm"));
            assertEquals(10, module.callInt("call_log", 200, 10));
            assertEquals(List.of("hello wasm"), List.copyOf(logged));
            assertArrayEquals(utf8("reply:hello wasm"), module.readMemory(1024, utf8("reply:hello wasm").length));
            assertEquals(List.of(65536), List.copyOf(contextMemorySizes));
            assertNotNull(lastContext.get());

            // The guest sees bytes written by the callback.
            module.writeMemory(300, new byte[]{42});
            assertEquals(42, module.callInt("read_byte", 300, 0));

            // Context objects are only valid during the callback.
            WasmHostContext stale = lastContext.get();
            WasmExecutionException staleError = assertThrows(WasmExecutionException.class, () -> stale.readMemory(0, 1));
            assertTrue(staleError.getMessage().contains("memory-aware host function"), staleError.getMessage());
            assertThrows(WasmExecutionException.class, stale::memorySizeBytes);

            // The failed context use did not disturb the module.
            assertEquals(42, module.callInt("call_add", 20, 22));
        }
    }

    @Test
    void memoryAwareHostFunctionRequiresAnExportedMemory() {
        String noMemory = """
                (module
                  (import "env" "host_log" (func $host_log (param i32 i32) (result i32)))
                  (func (export "call_log") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    call $host_log))
                """;
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withMemoryHostFunction("env", "host_log", (memory, ptr, len) -> 0);

        try (WasmModule module = WasmCore.loadModule(utf8(noMemory), options)) {
            WasmHostException error = assertThrows(WasmHostException.class, () -> module.callInt("call_log", 0, 0));
            assertEquals("env.host_log", error.hostFunction());
            assertEquals("call_log", error.functionName());
            assertTrue(error.getMessage().contains("requires the module to export linear memory"), error.getMessage());
        }
    }

    @Test
    void exceptionsInOtherHostKindsBecomeWasmHostException() {
        String wat = """
                (module
                  (import "env" "host_fail" (func $host_fail (param i64 i64) (result i64)))
                  (func (export "call_fail") (param i64 i64) (result i64)
                    local.get 0
                    local.get 1
                    call $host_fail))
                """;
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withLongHostFunction("env", "host_fail", (a, b) -> {
                    throw new IllegalStateException("long boom " + (a + b));
                });

        try (WasmModule module = WasmCore.loadModule(utf8(wat), options)) {
            WasmHostException error = assertThrows(WasmHostException.class,
                    () -> module.callLong("call_fail", 1L, 2L));
            assertEquals("env.host_fail", error.hostFunction());
            assertEquals(WasmTrapException.TrapKind.HOST_FUNCTION, error.kind());
            assertTrue(error.getMessage().contains("IllegalStateException"), error.getMessage());
            assertTrue(error.getMessage().contains("long boom 3"), error.getMessage());
        }
    }

    // ------------------------------------------------------------------
    // Generic call API
    // ------------------------------------------------------------------

    private static final String GENERIC_WAT = """
            (module
              (func (export "sum_mixed") (param i32 i64) (result i64)
                (i64.add (i64.extend_i32_s (local.get 0)) (local.get 1)))
              (func (export "swap") (param i32 i64 f32 f64) (result f64 i64)
                local.get 3
                local.get 1)
              (func (export "half_f32") (param f32) (result f32)
                (f32.mul (local.get 0) (f32.const 0.5)))
              (func (export "nothing") (nop))
              (func (export "boom") (param i32) (result i32)
                unreachable))
            """;

    @Test
    void genericCallSupportsMixedTypesAritiesAndMultiValueResults() {
        try (WasmModule module = WasmCore.loadModule(utf8(GENERIC_WAT))) {
            // (i32, i64) -> i64
            Object[] sum = module.call("sum_mixed", 40, 2L);
            assertArrayEquals(new Object[]{42L}, sum);

            // (i32, i64, f32, f64) -> (f64, i64): multi-value results in declaration order.
            Object[] swapped = module.call("swap", 1, 99L, 1.5f, 2.5d);
            assertArrayEquals(new Object[]{2.5d, 99L}, swapped);

            // (f32) -> f32
            assertArrayEquals(new Object[]{1.5f}, module.call("half_f32", 3.0f));

            // () -> ()
            assertArrayEquals(new Object[0], module.call("nothing"));

            // Wrong count / type mismatches are descriptive.
            WasmExecutionException count = assertThrows(WasmExecutionException.class,
                    () -> module.call("sum_mixed", 1));
            assertTrue(count.getMessage().contains("has signature (i32, i64) -> i64"), count.getMessage());
            assertTrue(count.getMessage().contains("1 argument(s) were supplied"), count.getMessage());

            WasmExecutionException type = assertThrows(WasmExecutionException.class,
                    () -> module.call("sum_mixed", 1L, 2L));
            assertTrue(type.getMessage().contains("argument 0 has type i64 (expected i32)"), type.getMessage());

            WasmExecutionException missing = assertThrows(WasmExecutionException.class,
                    () -> module.call("no_such_function"));
            assertTrue(missing.getMessage().contains("no_such_function"), missing.getMessage());

            // Traps keep their classification.
            WasmTrapException trap = assertThrows(WasmTrapException.class, () -> module.call("boom", 1));
            assertEquals(WasmTrapException.TrapKind.UNREACHABLE, trap.kind());
            assertEquals("boom", trap.functionName());

            // Unsupported Java argument types are rejected before the native call.
            assertThrows(IllegalArgumentException.class, () -> module.call("sum_mixed", "text", 2L));
            assertThrows(IllegalArgumentException.class, () -> module.call("sum_mixed", (Object) null, 2L));
            assertThrows(IllegalArgumentException.class, () -> module.call("sum_mixed", (short) 1, 2L));

            // The module stays usable.
            assertArrayEquals(new Object[]{43L}, module.call("sum_mixed", 41, 2L));
        }
    }

    // ------------------------------------------------------------------
    // 0/1-argument long and double calls
    // ------------------------------------------------------------------

    private static final String LONG_DOUBLE_WAT = """
            (module
              (func (export "big") (result i64)
                i64.const 1234567890123)
              (func (export "inc64") (param i64) (result i64)
                (i64.add (local.get 0) (i64.const 1)))
              (func (export "half") (result f64)
                f64.const 2.5)
              (func (export "double_it") (param f64) (result f64)
                (f64.add (local.get 0) (local.get 0))))
            """;

    @Test
    void zeroAndOneArgumentLongAndDoubleCalls() {
        try (WasmModule module = WasmCore.loadModule(utf8(LONG_DOUBLE_WAT))) {
            assertEquals(1_234_567_890_123L, module.callLong("big"));
            assertEquals(42L, module.callLong("inc64", 41L));
            assertEquals(2.5, module.callDouble("half"));
            assertEquals(3.0, module.callDouble("double_it", 1.5));

            WasmExecutionException wrongLong0 = assertThrows(WasmExecutionException.class, () -> module.callLong("inc64"));
            assertTrue(wrongLong0.getMessage().contains("() -> i64"), wrongLong0.getMessage());
            WasmExecutionException wrongLong1 = assertThrows(WasmExecutionException.class, () -> module.callLong("big", 1L));
            assertTrue(wrongLong1.getMessage().contains("(i64) -> i64"), wrongLong1.getMessage());
            WasmExecutionException wrongDouble0 = assertThrows(WasmExecutionException.class, () -> module.callDouble("double_it"));
            assertTrue(wrongDouble0.getMessage().contains("() -> f64"), wrongDouble0.getMessage());
            WasmExecutionException wrongDouble1 = assertThrows(WasmExecutionException.class, () -> module.callDouble("half", 1.0));
            assertTrue(wrongDouble1.getMessage().contains("(f64) -> f64"), wrongDouble1.getMessage());
        }
    }

    // ------------------------------------------------------------------
    // Export / import introspection
    // ------------------------------------------------------------------

    @Test
    void exportsAndImportsAreDescribedWithKindsAndSignatures() {
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> a + b)
                .withLongHostFunction("env", "host_mul64", (a, b) -> a * b)
                .withDoubleHostFunction("env", "host_mix", (a, b) -> a + b)
                .withVoidHostFunction("env", "host_note", (a, b) -> { })
                .withMemoryHostFunction("env", "host_log", (memory, ptr, len) -> len);

        try (WasmModule module = WasmCore.loadModule(utf8(ALL_HOSTS_WAT), options)) {
            List<WasmExport> exports = module.exports();
            assertTrue(exports.stream().anyMatch(e -> e.equals(
                    new WasmExport("call_add", WasmExternKind.FUNCTION, "(i32, i32) -> i32"))), exports.toString());
            assertTrue(exports.stream().anyMatch(e -> e.equals(
                    new WasmExport("call_mul64", WasmExternKind.FUNCTION, "(i64, i64) -> i64"))), exports.toString());
            assertTrue(exports.stream().anyMatch(e -> e.equals(
                    new WasmExport("call_mix", WasmExternKind.FUNCTION, "(f64, f64) -> f64"))), exports.toString());
            assertTrue(exports.stream().anyMatch(e -> e.equals(
                    new WasmExport("call_note", WasmExternKind.FUNCTION, "(i32, i32) -> ()"))), exports.toString());
            WasmExport memory = exports.stream().filter(e -> e.name().equals("memory")).findFirst().orElseThrow();
            assertEquals(WasmExternKind.MEMORY, memory.kind());
            assertTrue(memory.signature().contains("min=1 pages"), memory.signature());

            List<WasmImport> imports = module.imports();
            assertEquals(5, imports.size());
            assertTrue(imports.contains(new WasmImport("env", "host_add", WasmExternKind.FUNCTION, "(i32, i32) -> i32")), imports.toString());
            assertTrue(imports.contains(new WasmImport("env", "host_mul64", WasmExternKind.FUNCTION, "(i64, i64) -> i64")), imports.toString());
            assertTrue(imports.contains(new WasmImport("env", "host_mix", WasmExternKind.FUNCTION, "(f64, f64) -> f64")), imports.toString());
            assertTrue(imports.contains(new WasmImport("env", "host_note", WasmExternKind.FUNCTION, "(i32, i32) -> ()")), imports.toString());
            assertTrue(imports.contains(new WasmImport("env", "host_log", WasmExternKind.FUNCTION, "(i32, i32) -> i32")), imports.toString());

            // Sorted by name for exports, by module then name for imports.
            List<String> exportNames = exports.stream().map(WasmExport::name).toList();
            List<String> sortedNames = new ArrayList<>(exportNames);
            Collections.sort(sortedNames);
            assertEquals(sortedNames, exportNames);

            // hasExport agrees with the metadata.
            for (WasmExport export : exports) {
                assertTrue(module.hasExport(export.name()), export.name());
            }
            assertFalse(module.hasExport("host_add"), "imports are not exports");

            // Introspection reflects hot reloads.
            assertTrue(module.hotReload(utf8(ADD_ONLY_WAT)));
            assertEquals(List.of(new WasmExport("add", WasmExternKind.FUNCTION, "(i32, i32) -> i32")), module.exports());
            assertTrue(module.imports().isEmpty());
            assertFalse(module.hasExport("call_add"));
        }
    }

    private static final String ADD_ONLY_WAT =
            "(module (func (export \"add\") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))";

    @Test
    void bindingKindsAreExposedOnHostFunctionBindings() {
        WasmHostFunction intFn = (a, b) -> a + b;
        WasmHostFunctionLong longFn = (a, b) -> a + b;
        WasmHostFunctionDouble doubleFn = (a, b) -> a + b;
        WasmHostFunctionVoid voidFn = (a, b) -> { };
        WasmHostFunctionWithMemory memoryFn = (memory, a, b) -> a + b;

        HostFunctionBinding intBinding = HostFunctionBinding.of("env", "a", intFn);
        HostFunctionBinding longBinding = HostFunctionBinding.ofLong("env", "b", longFn);
        HostFunctionBinding doubleBinding = HostFunctionBinding.ofDouble("env", "c", doubleFn);
        HostFunctionBinding voidBinding = HostFunctionBinding.ofVoid("env", "d", voidFn);
        HostFunctionBinding memoryBinding = HostFunctionBinding.ofMemory("env", "e", memoryFn);

        assertEquals(HostFunctionBinding.Kind.INT2_INT, intBinding.kind());
        assertEquals(HostFunctionBinding.Kind.LONG2_LONG, longBinding.kind());
        assertEquals(HostFunctionBinding.Kind.DOUBLE2_DOUBLE, doubleBinding.kind());
        assertEquals(HostFunctionBinding.Kind.INT2_VOID, voidBinding.kind());
        assertEquals(HostFunctionBinding.Kind.INT2_INT_WITH_MEMORY, memoryBinding.kind());
        assertEquals(intBinding, HostFunctionBinding.of("env", "a", intFn));
        assertEquals(intBinding.hashCode(), HostFunctionBinding.of("env", "a", intFn).hashCode());

        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction(longBinding)
                .withHostFunction(doubleBinding)
                .withHostFunction(voidBinding)
                .withHostFunction(memoryBinding);
        assertEquals(List.of(longBinding, doubleBinding, voidBinding, memoryBinding), options.hostFunctions());
    }
}
