package dev.wasmcore;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Tests for {@link CompiledModule} (compile once, instantiate many), loading from
 * {@code byte[]}, zero/one-argument and void calls, linear-memory helpers and the
 * maximum module size limit.
 */
class WasmCompiledAndMemoryTest {

    private static Path v1Wasm() {
        String configured = System.getProperty("wasmcore.test.wasm.v1");
        Path path = configured != null && !configured.isBlank()
                ? Path.of(configured)
                : Path.of("../example-wasm/target/wasm32-unknown-unknown/release/wasmcore_example.wasm");
        assertTrue(Files.isRegularFile(path),
                () -> "Missing example wasm at " + path.toAbsolutePath() + "; run `./gradlew test` from the repo root.");
        return path;
    }

    private static byte[] utf8(String text) {
        return text.getBytes(StandardCharsets.UTF_8);
    }

    private static final String SHAPES_WAT = """
            (module
              (memory (export "memory") 1)
              (global $counter (mut i32) (i32.const 0))
              (func (export "bump") (result i32)
                (global.set $counter (i32.add (global.get $counter) (i32.const 1)))
                (global.get $counter))
              (func (export "inc") (param i32) (result i32)
                (i32.add (local.get 0) (i32.const 1)))
              (func (export "reset")
                (global.set $counter (i32.const 0)))
              (func (export "add") (param i32 i32) (result i32)
                (i32.add (local.get 0) (local.get 1)))
              (func (export "wasmcore_alloc") (param i32) (result i32)
                (i32.const 512))
              (func (export "read_byte") (param i32) (result i32)
                (i32.load8_u (local.get 0))))
            """;

    private static final String VALUE_V1_WAT =
            "(module (func (export \"value\") (result i32) i32.const 1))";

    private static final String VALUE_V2_WAT =
            "(module (func (export \"value\") (result i32) i32.const 2))";

    private static final String ADD_ONLY_WAT =
            "(module (func (export \"add\") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))";

    // ------------------------------------------------------------------
    // CompiledModule
    // ------------------------------------------------------------------

    @Test
    void compiledModuleCreatesIndependentInstances() {
        try (CompiledModule compiled = WasmCore.compileModule(utf8(SHAPES_WAT))) {
            assertFalse(compiled.isClosed());
            assertTrue(compiled.handle() > 0);

            try (WasmModule first = compiled.newInstance();
                 WasmModule second = compiled.newInstance(WasmModuleOptions.defaults().withFuelLimit(1_000_000))) {
                assertNotEquals(first.handle(), second.handle());
                assertNotEquals(first.handle(), compiled.handle());

                // Independent globals.
                assertEquals(1, first.callInt("bump"));
                assertEquals(2, first.callInt("bump"));
                assertEquals(1, second.callInt("bump"), "each instance has its own globals");

                // Independent linear memory.
                first.writeMemory(16, new byte[]{1, 2, 3});
                assertArrayEquals(new byte[]{1, 2, 3}, first.readMemory(16, 3));
                assertArrayEquals(new byte[3], second.readMemory(16, 3), "each instance has its own memory");

                // Instances are in-memory modules: no path, byte[] hot reload only.
                assertTrue(first.path().isEmpty());
                assertEquals(1_000_000, second.options().fuelLimit());
                assertThrows(IllegalStateException.class, first::hotReload);
                assertTrue(first.hotReload(utf8(VALUE_V2_WAT)));
                assertEquals(2, first.callInt("value"));
                assertEquals(2, second.callInt("bump"),
                        "the other instance keeps its own state and is unaffected by the swap");
            }
        }
    }

    @Test
    void compiledModuleLifecycle() {
        CompiledModule compiled = WasmCore.compileModule(utf8(ADD_ONLY_WAT));
        WasmModule first = compiled.newInstance();
        WasmModule second = compiled.newInstance();
        assertEquals(42, first.callInt("add", 10, 32));

        compiled.close();
        compiled.close(); // idempotent
        assertTrue(compiled.isClosed());
        assertThrows(IllegalStateException.class, compiled::handle);
        assertThrows(IllegalStateException.class, compiled::newInstance);

        // Existing instances keep working after the compiled module is released.
        assertEquals(42, first.callInt("add", 10, 32));
        assertEquals(42, second.callInt("add", 20, 22));
        first.close();
        second.close();
        assertTrue(first.isClosed());

        assertThrows(WasmLoadException.class, () -> WasmCore.compileModule(utf8("not wasm")));
        assertThrows(WasmLoadException.class, () -> WasmCore.compileModule(Path.of("does-not-exist.wasm")));
    }

    @Test
    void compileWithUnlimitedFuelBuildsOnlyTheRequestedVariant(@TempDir Path cache) throws Exception {
        WasmModuleOptions options = WasmModuleOptions.trustedCompute().withCacheDirectory(cache);
        assertThrows(WasmLoadException.class, () -> WasmCore.compileModule(utf8("not wasm"), options));
        try (CompiledModule compiled = WasmCore.compileModule(utf8(ADD_ONLY_WAT), options);
             WasmModule unlimited = compiled.newInstance(options)) {
            assertEquals(42, unlimited.callInt("add", 20, 22));
            try (var entries = Files.list(cache)) {
                assertEquals(1, entries.count());
            }

            try (WasmModule metered = compiled.newInstance()) {
                assertEquals(42, metered.callInt("add", 20, 22));
                assertTrue(metered.lastConsumedFuel() > 0);
            }
            try (var entries = Files.list(cache)) {
                assertEquals(2, entries.count());
            }
        }
    }

    @Test
    @Timeout(30)
    void compiledModuleSupportsConcurrentInstances() throws Exception {
        int instances = 4;
        int callsPerInstance = 250;
        try (CompiledModule compiled = WasmCore.compileModule(v1Wasm());
             ExecutorService pool = Executors.newFixedThreadPool(instances)) {
            List<WasmModule> modules = new ArrayList<>();
            try {
                for (int i = 0; i < instances; i++) {
                    modules.add(compiled.newInstance());
                }
                List<Future<Integer>> results = new ArrayList<>();
                for (int i = 0; i < callsPerInstance; i++) {
                    WasmModule target = modules.get(i % instances);
                    int left = i;
                    results.add(pool.submit(() -> target.callInt("add", left, 1)));
                }
                for (int i = 0; i < callsPerInstance; i++) {
                    assertEquals(i + 1, results.get(i).get(20, TimeUnit.SECONDS), "call " + i);
                }
            } finally {
                for (WasmModule module : modules) {
                    module.close();
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Loading from byte[] and hotReload(byte[])
    // ------------------------------------------------------------------

    @Test
    void loadModuleFromBytesAndHotReloadWithBytes() {
        try (WasmModule module = WasmCore.loadModule(utf8(VALUE_V1_WAT))) {
            assertTrue(module.path().isEmpty());
            assertEquals(1, module.callInt("value"));
            assertThrows(IllegalStateException.class, module::hotReload, "no file to re-read");

            assertTrue(module.hotReload(utf8(VALUE_V2_WAT)));
            assertEquals(2, module.callInt("value"));

            // A failed byte[] reload keeps the running instance.
            WasmLoadException error = assertThrows(WasmLoadException.class, () -> module.hotReload(utf8("not wasm")));
            assertTrue(error.getMessage().contains("compile"), error.getMessage());
            assertEquals(2, module.callInt("value"));

            // The byte[] reload also works on modules that were loaded from a file.
            assertTrue(module.hotReload(utf8(VALUE_V1_WAT)));
            assertEquals(1, module.callInt("value"));
        }
    }

    @Test
    void hotReloadWithBytesKeepsOptionsAndHostFunctions() {
        // Reuse the same WAT host shape through a byte[] module.
        String hostWatV1 = """
                (module
                  (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
                  (func (export "call_host_add") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    call $host_add))
                """;
        String hostWatV2 = """
                (module
                  (import "env" "host_add" (func $host_add (param i32 i32) (result i32)))
                  (func (export "call_host_add") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    call $host_add
                    i32.const 100
                    i32.add))
                """;
        WasmModuleOptions options = WasmModuleOptions.defaults()
                .withHostFunction("env", "host_add", (a, b) -> a + b);

        try (WasmModule module = WasmCore.loadModule(utf8(hostWatV1), options)) {
            assertEquals(42, module.callInt("call_host_add", 20, 22));
            assertTrue(module.hotReload(utf8(hostWatV2)));
            assertEquals(142, module.callInt("call_host_add", 20, 22));
        }
    }

    // ------------------------------------------------------------------
    // Zero/one-argument and void calls
    // ------------------------------------------------------------------

    @Test
    void callVariantsHandleZeroOneArgsAndVoid() {
        try (WasmModule module = WasmCore.loadModule(utf8(SHAPES_WAT))) {
            assertEquals(1, module.callInt("bump"));
            assertEquals(2, module.callInt("bump"));
            module.callVoid("reset");
            assertEquals(1, module.callInt("bump"));
            assertEquals(42, module.callInt("inc", 41));

            WasmExecutionException wrongZero = assertThrows(WasmExecutionException.class, () -> module.callInt("inc"));
            assertTrue(wrongZero.getMessage().contains("() -> i32"), wrongZero.getMessage());
            WasmExecutionException wrongOne = assertThrows(WasmExecutionException.class, () -> module.callInt("reset", 1));
            assertTrue(wrongOne.getMessage().contains("(i32) -> i32"), wrongOne.getMessage());
            WasmExecutionException wrongVoid = assertThrows(WasmExecutionException.class, () -> module.callVoid("bump"));
            assertTrue(wrongVoid.getMessage().contains("() -> ()"), wrongVoid.getMessage());
        }
    }

    // ------------------------------------------------------------------
    // Memory helpers
    // ------------------------------------------------------------------

    @Test
    void memoryHelpersExposeLinearMemory() {
        try (WasmModule module = WasmCore.loadModule(utf8(SHAPES_WAT))) {
            assertEquals(64 * 1024, module.memorySizeBytes());

            module.writeMemory(100, utf8("hello"));
            assertArrayEquals(utf8("hello"), module.readMemory(100, 5));
            assertArrayEquals(new byte[0], module.readMemory(100, 0));

            int ptr = module.allocate(16);
            assertEquals(512, ptr);
            module.writeMemory(ptr, new byte[]{7, 8, 9});
            assertEquals(7, module.callInt("read_byte", ptr), "the guest sees the bytes written by the host");

            WasmExecutionException readOob = assertThrows(WasmExecutionException.class, () -> module.readMemory(65534, 4));
            assertTrue(readOob.getMessage().contains("out of bounds"), readOob.getMessage());
            WasmExecutionException writeOob = assertThrows(WasmExecutionException.class,
                    () -> module.writeMemory(65535, new byte[]{1, 2}));
            assertTrue(writeOob.getMessage().contains("out of bounds"), writeOob.getMessage());

            // Offsets are unsigned wasm addresses: -1 is 0xFFFFFFFF, which is out of bounds here.
            WasmExecutionException high = assertThrows(WasmExecutionException.class, () -> module.readMemory(-1, 1));
            assertTrue(high.getMessage().contains("out of bounds"), high.getMessage());

            assertThrows(IllegalArgumentException.class, () -> module.readMemory(0, -1));
            assertThrows(IllegalArgumentException.class, () -> module.allocate(-1));
            assertThrows(NullPointerException.class, () -> module.writeMemory(0, null));

            // The failed helper calls did not damage the module.
            assertEquals(42, module.callInt("add", 10, 32));
        }

        // A module without an exported memory reports clear errors.
        try (WasmModule noMemory = WasmCore.loadModule(utf8(ADD_ONLY_WAT))) {
            WasmExecutionException sizeError = assertThrows(WasmExecutionException.class, noMemory::memorySizeBytes);
            assertTrue(sizeError.getMessage().contains("memory"), sizeError.getMessage());
            WasmExecutionException allocError = assertThrows(WasmExecutionException.class, () -> noMemory.allocate(8));
            assertTrue(allocError.getMessage().contains("wasmcore_alloc"), allocError.getMessage());
        }
    }

    // ------------------------------------------------------------------
    // Maximum module size
    // ------------------------------------------------------------------

    @Test
    void maxModuleBytesRejectsOversizedInputs() {
        byte[] wat = utf8(SHAPES_WAT);
        WasmModuleOptions tiny = WasmModuleOptions.defaults().withMaxModuleBytes(16);

        WasmLoadException loadError = assertThrows(WasmLoadException.class, () -> WasmCore.loadModule(wat, tiny));
        assertTrue(loadError.getMessage().contains("too large"), loadError.getMessage());
        assertThrows(WasmLoadException.class, () -> WasmCore.compileModule(wat, tiny));

        WasmModuleOptions enough = WasmModuleOptions.defaults().withMaxModuleBytes(wat.length);
        try (WasmModule module = WasmCore.loadModule(wat, enough)) {
            assertEquals(42, module.callInt("add", 10, 32));

            // A reload with bytes larger than the configured limit is rejected; the old
            // instance keeps running.
            byte[] oversized = new byte[wat.length + 1];
            WasmLoadException reloadError = assertThrows(WasmLoadException.class, () -> module.hotReload(oversized));
            assertTrue(reloadError.getMessage().contains("too large"), reloadError.getMessage());
            assertEquals(42, module.callInt("add", 10, 32));
        }
    }

    // ------------------------------------------------------------------
    // Path accessor
    // ------------------------------------------------------------------

    @Test
    void fileBackedModuleExposesItsAbsolutePath() {
        try (WasmModule fileBacked = WasmCore.loadModule(v1Wasm());
             WasmModule inMemory = WasmCore.loadModule(utf8(SHAPES_WAT))) {
            assertTrue(fileBacked.path().isPresent());
            assertTrue(fileBacked.path().get().isAbsolute());
            assertEquals(v1Wasm().toAbsolutePath().normalize(), fileBacked.path().get());
            assertTrue(inMemory.path().isEmpty());
            assertTrue(fileBacked.toString().contains("WasmModule[source="));
            assertTrue(inMemory.toString().contains("WasmModule[source=<in-memory module>"));
        }
    }

    @Test
    void callBytesDirectHandlesZeroLengthSlicesAtNonZeroOffset() {
        try (WasmModule module = WasmCore.loadModule(v1Wasm())) {
            java.nio.ByteBuffer input = java.nio.ByteBuffer.allocateDirect(16);
            input.position(16); // empty slice at non-zero offset
            java.nio.ByteBuffer output = java.nio.ByteBuffer.allocateDirect(16);
            output.position(16); // empty slice at non-zero offset

            int written = module.callBytes("bytes_xor", input, output);
            assertEquals(0, written);
            assertEquals(16, input.position());
            assertEquals(16, output.position());
        }
    }
}
