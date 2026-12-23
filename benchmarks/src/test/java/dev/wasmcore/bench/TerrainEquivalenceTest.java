package dev.wasmcore.bench;

import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmModule;
import dev.wasmcore.WasmModuleOptions;
import org.junit.jupiter.api.Test;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.file.Path;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

class TerrainEquivalenceTest {

    private static Path terrainWasmPath() {
        String prop = System.getProperty("wasmcore.bench.terrain.wasm");
        if (prop == null || prop.isBlank()) {
            throw new IllegalStateException("System property wasmcore.bench.terrain.wasm is not set");
        }
        return Path.of(prop);
    }

    @Test
    void javaAndWasmProduceByteForByteIdenticalChunks() {
        long[] seeds = {0L, 42L, 0xCAFE_BABE_1234_5678L, -9876543210123L};
        int[][] coords = {{0, 0}, {1, -2}, {-15, 33}};

        WasmModuleOptions options = WasmModuleOptions.defaults().withFuelLimit(500_000_000L);
        try (WasmModule module = WasmCore.loadModule(terrainWasmPath(), options)) {
            byte[] javaOpt = new byte[TerrainGenerator.CHUNK_VOLUME];
            ByteBuffer directIn = ByteBuffer.allocateDirect(16).order(ByteOrder.LITTLE_ENDIAN);
            ByteBuffer directOut = ByteBuffer.allocateDirect(TerrainGenerator.CHUNK_VOLUME);

            for (long seed : seeds) {
                for (int[] c : coords) {
                    int cx = c[0];
                    int cz = c[1];

                    byte[] javaIdio = TerrainGenerator.generateIdiomatic(seed, cx, cz);
                    TerrainGenerator.generateOptimized(seed, cx, cz, javaOpt);
                    assertArrayEquals(javaIdio, javaOpt, "idiomatic vs optimized mismatch at " + cx + "," + cz);

                    byte[] input = TerrainGenerator.encodeInput(seed, cx, cz);
                    byte[] wasmBytes = module.callBytes("generate_chunk", input);
                    assertEquals(TerrainGenerator.CHUNK_VOLUME, wasmBytes.length);
                    assertArrayEquals(javaOpt, wasmBytes,
                            "Java vs WASM byte[] mismatch for seed=" + seed + " chunk=(" + cx + "," + cz + ")");

                    TerrainGenerator.writeInput(seed, cx, cz, directIn);
                    directOut.clear();
                    int written = module.callBytes("generate_chunk", directIn, directOut);
                    assertEquals(TerrainGenerator.CHUNK_VOLUME, written);
                    byte[] directArr = new byte[TerrainGenerator.CHUNK_VOLUME];
                    directOut.flip();
                    directOut.get(directArr);
                    assertArrayEquals(javaOpt, directArr,
                            "Java vs WASM direct ByteBuffer mismatch for seed=" + seed + " chunk=(" + cx + "," + cz + ")");

                    assertTrue(module.lastConsumedFuel() > 0L);
                }
            }
        }
    }
}
