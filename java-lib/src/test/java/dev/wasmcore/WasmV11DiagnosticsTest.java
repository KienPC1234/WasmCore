package dev.wasmcore;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WasmV11DiagnosticsTest {

    private static final byte[] BACKTRACE_WAT = """
            (module
              (func $inner
                unreachable)
              (func $middle
                call $inner)
              (func (export "outer")
                call $middle))
            """.getBytes(StandardCharsets.UTF_8);

    private static final byte[] MEMORY_WAT = """
            (module
              (memory (export "memory") 1 4)
              (func (export "grow") (param i32) (result i32)
                local.get 0
                memory.grow))
            """.getBytes(StandardCharsets.UTF_8);

    private static final byte[] NO_MEMORY_WAT = """
            (module
              (func (export "add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.add))
            """.getBytes(StandardCharsets.UTF_8);

    @Test
    void trapExceptionIncludesWasmBacktrace() {
        try (WasmModule mod = WasmCore.loadModule(BACKTRACE_WAT)) {
            WasmTrapException trap = assertThrows(WasmTrapException.class, () -> mod.callVoid("outer"));
            assertEquals(WasmTrapException.TrapKind.UNREACHABLE, trap.kind());
            String msg = trap.getMessage();
            assertTrue(msg.contains("wasm backtrace:"), msg);
            assertTrue(msg.contains("inner"), msg);
            assertTrue(msg.contains("middle"), msg);
            assertTrue(msg.contains("outer"), msg);
        }
    }

    @Test
    void memoryDiagnosticsTrackInitialSizeGrowthAbsenceAndClose() {
        WasmModule mod = WasmCore.loadModule(MEMORY_WAT);
        assertEquals(65_536L, mod.memorySizeBytes());
        assertEquals(1L, mod.memoryPages());

        assertEquals(1, mod.callInt("grow", 2));
        assertEquals(3L * 65_536L, mod.memorySizeBytes());
        assertEquals(3L, mod.memoryPages());

        mod.close();
        assertThrows(IllegalStateException.class, mod::memorySizeBytes);
        assertThrows(IllegalStateException.class, mod::memoryPages);

        try (WasmModule noMem = WasmCore.loadModule(NO_MEMORY_WAT)) {
            assertThrows(WasmExecutionException.class, noMem::memorySizeBytes);
            assertThrows(WasmExecutionException.class, noMem::memoryPages);
        }
    }

    @Test
    void debugInfoDefaultsFalseAndIsolatesAotCache(@TempDir Path cacheDir) throws Exception {
        assertFalse(WasmModuleOptions.defaults().debugInfo());
        assertFalse(WasmModuleOptions.trustedCompute().debugInfo());
        assertFalse(WasmModuleOptions.sandboxed().debugInfo());

        WasmModuleOptions releaseOpts = WasmModuleOptions.defaults()
                .withCacheDirectory(cacheDir)
                .withDebugInfo(false);
        WasmModuleOptions debugOpts = WasmModuleOptions.defaults()
                .withCacheDirectory(cacheDir)
                .withDebugInfo(true);

        try (WasmModule rel = WasmCore.loadModule(NO_MEMORY_WAT, releaseOpts);
             WasmModule dbg = WasmCore.loadModule(NO_MEMORY_WAT, debugOpts)) {
            assertEquals(42, rel.callInt("add", 10, 32));
            assertEquals(42, dbg.callInt("add", 10, 32));
        }

        long cwasmCount;
        try (Stream<Path> files = Files.list(cacheDir)) {
            cwasmCount = files.filter(p -> p.toString().endsWith(".cwasm")).count();
        }
        assertEquals(2L, cwasmCount, "release and debug builds must use distinct AOT cache entries");
    }
}
