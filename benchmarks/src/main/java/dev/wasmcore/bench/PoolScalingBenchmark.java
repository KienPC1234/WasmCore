package dev.wasmcore.bench;

import dev.wasmcore.CompiledModule;
import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmModuleOptions;
import dev.wasmcore.WasmModulePool;
import org.openjdk.jmh.annotations.Benchmark;
import org.openjdk.jmh.annotations.BenchmarkMode;
import org.openjdk.jmh.annotations.Level;
import org.openjdk.jmh.annotations.Mode;
import org.openjdk.jmh.annotations.OutputTimeUnit;
import org.openjdk.jmh.annotations.Scope;
import org.openjdk.jmh.annotations.Setup;
import org.openjdk.jmh.annotations.State;
import org.openjdk.jmh.annotations.TearDown;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.TimeUnit;

/**
 * Multi-threaded throughput benchmark comparing Pure Java vs {@link WasmModulePool}
 * on 3D voxel A* pathfinding (4 mazes per op) across 1, 2, and 4 threads.
 */
@BenchmarkMode(Mode.Throughput)
@OutputTimeUnit(TimeUnit.SECONDS)
public class PoolScalingBenchmark {

    private static final int POOL_SIZE = Math.max(4, Math.min(8, Runtime.getRuntime().availableProcessors()));

    @State(Scope.Benchmark)
    public static class SharedState {
        CompiledModule compiled;
        WasmModulePool unlimitedPool;
        WasmModulePool meteredPool;

        @Setup(Level.Trial)
        public void setup() throws IOException {
            Path wasmPath = Path.of(System.getProperty("wasmcore.bench.pathfind.wasm"));
            byte[] wasmBytes = Files.readAllBytes(wasmPath);
            compiled = WasmCore.compileModule(wasmBytes);
            unlimitedPool = WasmModulePool.create(compiled, WasmModuleOptions.trustedCompute(), POOL_SIZE);
            meteredPool = WasmModulePool.create(
                    compiled,
                    WasmModuleOptions.defaults().withFuelLimit(500_000_000L),
                    POOL_SIZE);
            unlimitedPool.prewarm(POOL_SIZE);
            meteredPool.prewarm(POOL_SIZE);
        }

        @TearDown(Level.Trial)
        public void tearDown() {
            if (unlimitedPool != null) {
                unlimitedPool.close();
            }
            if (meteredPool != null) {
                meteredPool.close();
            }
            if (compiled != null) {
                compiled.close();
            }
        }
    }

    @State(Scope.Thread)
    public static class ThreadState {
        int seed;
        int sx, sy, sz;
        int gx, gy, gz;
        int runs;
        PathfindingGenerator.Scratch scratch;
        ByteBuffer inputDirect;
        ByteBuffer outputDirect;

        @Setup(Level.Trial)
        public void setup() {
            seed = 42;
            sx = 1; sy = 1; sz = 1;
            gx = 30; gy = 14; gz = 30;
            runs = 4;
            scratch = new PathfindingGenerator.Scratch();
            inputDirect = ByteBuffer.allocateDirect(32).order(ByteOrder.LITTLE_ENDIAN);
            inputDirect.putInt(0, seed);
            inputDirect.putInt(4, sx);
            inputDirect.putInt(8, sy);
            inputDirect.putInt(12, sz);
            inputDirect.putInt(16, gx);
            inputDirect.putInt(20, gy);
            inputDirect.putInt(24, gz);
            inputDirect.putInt(28, runs);
            outputDirect = ByteBuffer.allocateDirect(16).order(ByteOrder.LITTLE_ENDIAN);
        }
    }

    @Benchmark
    public long javaIdiomatic(ThreadState ts) {
        PathfindingGenerator.Result r =
                PathfindingGenerator.solveIdiomatic(ts.seed, ts.sx, ts.sy, ts.sz, ts.gx, ts.gy, ts.gz, ts.runs);
        return r.totalCost() ^ r.totalExpanded();
    }

    @Benchmark
    public long javaOptimized(ThreadState ts) {
        PathfindingGenerator.Result r =
                PathfindingGenerator.solveOptimized(ts.scratch, ts.seed, ts.sx, ts.sy, ts.sz, ts.gx, ts.gy, ts.gz, ts.runs);
        return r.totalCost() ^ r.totalExpanded();
    }

    @Benchmark
    public long wasmPoolUnlimited(SharedState shared, ThreadState ts) {
        return shared.unlimitedPool.withModule(mod -> {
            ts.inputDirect.position(0).limit(32);
            ts.outputDirect.position(0).limit(16);
            mod.callBytes("solve_astar_batch", ts.inputDirect, ts.outputDirect);
            return ts.outputDirect.getLong(0) ^ ts.outputDirect.getLong(8);
        });
    }

    @Benchmark
    public long wasmPoolMetered(SharedState shared, ThreadState ts) {
        return shared.meteredPool.withModule(mod -> {
            ts.inputDirect.position(0).limit(32);
            ts.outputDirect.position(0).limit(16);
            mod.callBytes("solve_astar_batch", ts.inputDirect, ts.outputDirect);
            return ts.outputDirect.getLong(0) ^ ts.outputDirect.getLong(8);
        });
    }
}
