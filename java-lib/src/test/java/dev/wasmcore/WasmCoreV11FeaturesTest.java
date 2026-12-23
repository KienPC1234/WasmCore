package dev.wasmcore;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WasmCoreV11FeaturesTest {

    private static Path wasmV1Path() {
        return Path.of(System.getProperty("wasmcore.test.wasm.v1"));
    }

    private static Path wasmV2Path() {
        return Path.of(System.getProperty("wasmcore.test.wasm.v2"));
    }

    private static Path wasiModulePath() {
        return Path.of(System.getProperty("wasmcore.test.wasi"));
    }

    @Test
    void exampleWasmExportsGuestCrateAllocatorAndBytesHelper() {
        try (WasmModule module = WasmCore.loadModule(wasmV1Path())) {
            assertTrue(module.hasExport("wasmcore_alloc"));
            assertTrue(module.hasExport("wasmcore_dealloc"));
            assertTrue(module.hasExport("bytes_xor"));

            byte[] input = "WasmCore".getBytes(StandardCharsets.UTF_8);
            byte[] expected = new byte[input.length];
            for (int i = 0; i < input.length; i++) {
                expected[i] = (byte) (input[i] ^ 0xAA);
            }
            assertArrayEquals(expected, module.callBytes("bytes_xor", input));
        }
    }

    @Test
    void wasiStreamingCallbacksWorkWithCaptureCapAndExceptions() {
        StringBuilder outStream = new StringBuilder();
        StringBuilder errStream = new StringBuilder();

        WasiOptions wasi = WasiOptions.defaults()
                .withArg("stream.wasm")
                .withEnv("WASMCORE_MODE", "streaming")
                .withCaptureOutput(true)
                .onStdout(outStream::append)
                .onStderr(errStream::append);

        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), WasmModuleOptions.defaults().withWasi(wasi))) {
            module.callVoid("_start");
            String out = outStream.toString();
            String err = errStream.toString();
            assertTrue(out.contains("args=stream.wasm"), out);
            assertTrue(out.contains("env=streaming"), out);
            assertTrue(err.contains("stderr_ok=true"), err);
            // Existing capture buffer remains intact alongside streaming callbacks.
            assertEquals(out, module.drainStdoutUtf8());
            assertEquals(err, module.drainStderrUtf8());
        }

        // Byte cap applies to streamed callbacks too.
        StringBuilder capped = new StringBuilder();
        WasiOptions cappedWasi = WasiOptions.defaults()
                .withMaxOutputBytes(12)
                .onStdout(capped::append);
        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), WasmModuleOptions.defaults().withWasi(cappedWasi))) {
            module.callVoid("_start");
            assertEquals(12, capped.toString().getBytes(StandardCharsets.UTF_8).length);
            assertEquals("", module.drainStdoutUtf8());
        }

        // Exceptions thrown inside callbacks must not crash the JVM or abort the guest.
        WasiOptions throwingWasi = WasiOptions.defaults()
                .withCaptureOutput(true)
                .onStdout(chunk -> {
                    throw new IllegalStateException("callback boom");
                })
                .onStderr(chunk -> {
                    throw new RuntimeException("stderr boom");
                });
        try (WasmModule module = WasmCore.loadModule(wasiModulePath(), WasmModuleOptions.defaults().withWasi(throwingWasi))) {
            module.callVoid("_start");
            assertTrue(module.drainStdoutUtf8().contains("map_sum=3"));
            assertTrue(module.drainStderrUtf8().contains("stderr_ok=true"));
        }
    }

    @Test
    void diskAotCacheHitsInvalidatesAndRecoversFromCorruption(@TempDir Path cacheDir) throws Exception {
        WasmModuleOptions options = WasmModuleOptions.defaults().withCacheDirectory(cacheDir);

        // First load populates the cache.
        try (WasmModule m1 = WasmCore.loadModule(wasmV1Path(), options)) {
            assertEquals(42, m1.callInt("add", 10, 32));
        }
        List<Path> entriesV1;
        try (Stream<Path> s = Files.list(cacheDir)) {
            entriesV1 = s.filter(p -> p.getFileName().toString().endsWith(".cwasm")).toList();
        }
        assertEquals(1, entriesV1.size());
        Path cachedV1 = entriesV1.get(0);

        // Second load hits the cached artifact.
        try (WasmModule m2 = WasmCore.loadModule(wasmV1Path(), options)) {
            assertEquals(42, m2.callInt("add", 10, 32));
        }

        // Different bytes produce a distinct cache entry (invalidation by SHA-256).
        try (WasmModule m3 = WasmCore.loadModule(wasmV2Path(), options)) {
            assertEquals(43, m3.callInt("add", 10, 32));
        }
        try (Stream<Path> s = Files.list(cacheDir)) {
            assertEquals(2, s.filter(p -> p.getFileName().toString().endsWith(".cwasm")).count());
        }

        // Corrupt the v1 entry; loading must fall back silently and overwrite it.
        byte[] garbage = "not-a-valid-cwasm".getBytes(StandardCharsets.UTF_8);
        Files.write(cachedV1, garbage);
        try (WasmModule m4 = WasmCore.loadModule(wasmV1Path(), options)) {
            assertEquals(42, m4.callInt("add", 10, 32));
        }
        byte[] repaired = Files.readAllBytes(cachedV1);
        assertTrue(repaired.length > garbage.length);
    }

    @Test
    void fuelIntrospectionTracksLastCallAndUpdatesAcrossCalls() {
        WasmModuleOptions options = WasmModuleOptions.defaults().withFuelLimit(100_000L);
        try (WasmModule module = WasmCore.loadModule(wasmV1Path(), options)) {
            assertEquals(0L, module.lastConsumedFuel());

            assertEquals(42, module.callInt("add", 10, 32));
            long addFuel = module.lastConsumedFuel();
            assertTrue(addFuel > 0L, "expected positive fuel for add(), got " + addFuel);

            assertEquals(5, module.callInt("count_loop", 5, 0));
            long smallLoopFuel = module.lastConsumedFuel();
            assertTrue(smallLoopFuel > addFuel, "small loop should cost more fuel than add()");

            assertEquals(500, module.callInt("count_loop", 500, 0));
            long largeLoopFuel = module.lastConsumedFuel();
            assertTrue(largeLoopFuel > smallLoopFuel, "large loop should cost more fuel than small loop");

            assertThrows(WasmFuelExhaustedException.class, () -> module.callInt("spin_forever", 0, 0));
            assertEquals(100_000L, module.lastConsumedFuel());
        }
    }
}
