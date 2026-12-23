package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.List;
import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WasmCoreQoLTest {

    private static final byte[] ADD_WAT = """
            (module
              (func (export "add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.add))
            """.getBytes(StandardCharsets.UTF_8);

    private static final byte[] WASI_IMPORT_WAT = """
            (module
              (import "wasi_snapshot_preview1" "sched_yield" (func $y (result i32)))
              (func (export "run") (result i32)
                call $y))
            """.getBytes(StandardCharsets.UTF_8);

    private static ClassLoader singleResourceLoader(String resourceName, byte[] bytes) {
        return new ClassLoader(WasmCoreQoLTest.class.getClassLoader()) {
            @Override
            public InputStream getResourceAsStream(String name) {
                return resourceName.equals(name) ? new ByteArrayInputStream(bytes) : null;
            }
        };
    }

    @Test
    void loadAndCompileResourceWorkWithOrWithoutLeadingSlash() {
        ClassLoader loader = singleResourceLoader("assets/test/add.wasm", ADD_WAT);

        try (WasmModule mod1 = WasmCore.loadResource(loader, "assets/test/add.wasm");
             WasmModule mod2 = WasmCore.loadResource(loader, "/assets/test/add.wasm",
                     WasmModuleOptions.trustedCompute())) {
            assertEquals(42, mod1.callInt("add", 10, 32));
            assertEquals(9, mod2.callInt("add", 4, 5));
        }

        try (CompiledModule compiled = WasmCore.compileResource(loader, "/assets/test/add.wasm");
             WasmModule instance = compiled.newInstance(WasmModuleOptions.sandboxed())) {
            assertEquals(7, instance.callInt("add", 3, 4));
        }

        WasmLoadException missing = assertThrows(WasmLoadException.class,
                () -> WasmCore.loadResource(loader, "assets/test/missing.wasm"));
        assertTrue(missing.getMessage().contains("assets/test/missing.wasm"), missing.getMessage());

        WasmLoadException missingCompile = assertThrows(WasmLoadException.class,
                () -> WasmCore.compileResource(loader, "assets/test/missing.wasm"));
        assertTrue(missingCompile.getMessage().contains("assets/test/missing.wasm"), missingCompile.getMessage());
    }

    @Test
    void optionPresetsConfigureExpectedDefaults() {
        WasmModuleOptions trusted = WasmModuleOptions.trustedCompute();
        assertEquals(0L, trusted.fuelLimit());
        assertTrue(trusted.timeoutMillis() > 0L);
        assertTrue(trusted.wasiOptions().isEmpty());

        WasmModuleOptions sandboxed = WasmModuleOptions.sandboxed();
        assertTrue(sandboxed.fuelLimit() > 0L);
        assertTrue(sandboxed.memoryLimitBytes() < WasmModuleOptions.DEFAULT_MEMORY_LIMIT_BYTES);
        assertTrue(sandboxed.timeoutMillis() > 0L && sandboxed.timeoutMillis() <= 100L);
        assertTrue(sandboxed.wasiOptions().isEmpty());
    }

    @Test
    void modulePoolScalesConcurrentlyAndReleasesOnException() throws Exception {
        try (CompiledModule compiled = WasmCore.compileModule(ADD_WAT);
             WasmModulePool pool = WasmModulePool.create(compiled, WasmModuleOptions.trustedCompute(), 4)) {
            assertEquals(4, pool.maxInstances());
            assertFalse(pool.isClosed());

            CountDownLatch allInside = new CountDownLatch(4);
            Set<Long> seenHandles = ConcurrentHashMap.newKeySet();
            ExecutorService executor = Executors.newFixedThreadPool(8);
            try {
                List<Future<Integer>> futures = new ArrayList<>();
                for (int i = 0; i < 8; i++) {
                    int value = i;
                    futures.add(executor.submit(() -> pool.withModule(mod -> {
                        seenHandles.add(mod.handle());
                        allInside.countDown();
                        try {
                            allInside.await(2, TimeUnit.SECONDS);
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                        }
                        return mod.callInt("add", value, 100);
                    })));
                }

                for (int i = 0; i < 8; i++) {
                    assertEquals(100 + i, futures.get(i).get(5, TimeUnit.SECONDS));
                }
                assertEquals(4, seenHandles.size(), "pool should have created 4 distinct concurrent instances");
            } finally {
                executor.shutdownNow();
            }

            // Throwing inside a task must return the borrowed instance to the pool.
            assertThrows(IllegalArgumentException.class, () -> pool.withModule(mod -> {
                throw new IllegalArgumentException("task boom");
            }));
            AtomicInteger voidSum = new AtomicInteger();
            pool.withModuleVoid(mod -> voidSum.set(mod.callInt("add", 20, 22)));
            assertEquals(42, voidSum.get());

            pool.close();
            assertTrue(pool.isClosed());
            assertThrows(IllegalStateException.class, () -> pool.withModule(mod -> mod.callInt("add", 1, 2)));
        }
    }

    @Test
    void missingWasiImportThrowsActionableHint() {
        WasmLoadException error = assertThrows(WasmLoadException.class,
                () -> WasmCore.loadModule(WASI_IMPORT_WAT));
        assertTrue(error.getMessage().contains("wasi_snapshot_preview1"), error.getMessage());
        assertTrue(error.getMessage().contains("withWasi(WasiOptions.defaults())"), error.getMessage());
    }

    @Test
    void runtimeInfoReturnsValidDiagnostics() {
        WasmRuntimeInfo info = WasmCore.runtimeInfo();
        assertNotNull(info);
        assertFalse(info.version().isBlank());
        assertTrue(Set.of("windows", "linux", "macos").contains(info.os()), info.os());
        assertTrue(Set.of("x86_64", "aarch64").contains(info.arch()), info.arch());
        assertFalse(info.wasmtimeVersion().isBlank());
        assertNotNull(info.nativeLibraryPath());
        assertTrue(Files.isRegularFile(info.nativeLibraryPath()), "native library path should exist");
    }
}
