package dev.wasmcore.bench;

import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmModule;
import dev.wasmcore.WasmModuleOptions;
import org.junit.jupiter.api.Test;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.file.Path;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

class PathfindingEquivalenceTest {

    @Test
    void javaAndWasmProduceIdenticalAStarResults() {
        int seed = 42;
        int sx = 1, sy = 1, sz = 1;
        int gx = 30, gy = 14, gz = 30;
        int runs = 8;

        PathfindingGenerator.Result idiomatic =
                PathfindingGenerator.solveIdiomatic(seed, sx, sy, sz, gx, gy, gz, runs);
        PathfindingGenerator.Result optimized =
                PathfindingGenerator.solveOptimized(new PathfindingGenerator.Scratch(),
                        seed, sx, sy, sz, gx, gy, gz, runs);

        assertEquals(idiomatic, optimized, "javaIdiomatic and javaOptimized must agree");
        assertTrue(idiomatic.totalExpanded() > 0);

        Path wasmPath = Path.of(System.getProperty("wasmcore.bench.pathfind.wasm"));
        try (WasmModule mod = WasmCore.loadModule(wasmPath, WasmModuleOptions.trustedCompute())) {
            ByteBuffer in = ByteBuffer.allocateDirect(32).order(ByteOrder.LITTLE_ENDIAN);
            in.putInt(0, seed)
                    .putInt(4, sx).putInt(8, sy).putInt(12, sz)
                    .putInt(16, gx).putInt(20, gy).putInt(24, gz)
                    .putInt(28, runs);
            ByteBuffer out = ByteBuffer.allocateDirect(16).order(ByteOrder.LITTLE_ENDIAN);
            int written = mod.callBytes("solve_astar_batch", in, out);
            assertEquals(16, written);
            assertEquals(idiomatic.totalCost(), out.getLong(0), "totalCost mismatch");
            assertEquals(idiomatic.totalExpanded(), out.getLong(8), "totalExpanded mismatch");
        }
    }
}
