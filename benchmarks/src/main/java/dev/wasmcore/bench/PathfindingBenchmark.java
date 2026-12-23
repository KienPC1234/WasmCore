package dev.wasmcore.bench;

import dev.wasmcore.WasmCore;
import dev.wasmcore.WasmFunction;
import dev.wasmcore.WasmModule;
import dev.wasmcore.WasmModuleOptions;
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
 * Apples-to-apples JMH benchmark comparing Pure Java vs WasmCore (Rust/WASM) on
 * branch-heavy 3D voxel A* pathfinding across 16 deterministic mazes per op.
 */
@BenchmarkMode(Mode.AverageTime)
@OutputTimeUnit(TimeUnit.MILLISECONDS)
@State(Scope.Thread)
public class PathfindingBenchmark {

    private int seed;
    private int sx, sy, sz;
    private int gx, gy, gz;
    private int runs;

    private PathfindingGenerator.Scratch scratch;
    private WasmModule meteredModule;
    private WasmModule fastModule;
    private WasmFunction meteredFn;
    private WasmFunction fastFn;
    private ByteBuffer inputDirect;
    private ByteBuffer outputDirect;

    @Setup(Level.Trial)
    public void setup() throws IOException {
        seed = 42;
        sx = 1; sy = 1; sz = 1;
        gx = 30; gy = 14; gz = 30;
        runs = 16;

        Path wasmPath = Path.of(System.getProperty("wasmcore.bench.pathfind.wasm"));
        byte[] wasmBytes = Files.readAllBytes(wasmPath);

        scratch = new PathfindingGenerator.Scratch();
        meteredModule = WasmCore.loadModule(wasmBytes,
                WasmModuleOptions.defaults().withFuelLimit(500_000_000L));
        fastModule = WasmCore.loadModule(wasmBytes, WasmModuleOptions.trustedCompute());
        meteredFn = meteredModule.resolveFunction("solve_astar_batch");
        fastFn = fastModule.resolveFunction("solve_astar_batch");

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

    @TearDown(Level.Trial)
    public void tearDown() {
        if (meteredModule != null) {
            meteredModule.close();
        }
        if (fastModule != null) {
            fastModule.close();
        }
    }

    @Benchmark
    public long javaIdiomatic() {
        PathfindingGenerator.Result r =
                PathfindingGenerator.solveIdiomatic(seed, sx, sy, sz, gx, gy, gz, runs);
        return r.totalCost() ^ r.totalExpanded();
    }

    @Benchmark
    public long javaOptimized() {
        PathfindingGenerator.Result r =
                PathfindingGenerator.solveOptimized(scratch, seed, sx, sy, sz, gx, gy, gz, runs);
        return r.totalCost() ^ r.totalExpanded();
    }

    @Benchmark
    public long wasmCoreMeteredDirect() {
        inputDirect.position(0).limit(32);
        outputDirect.position(0).limit(16);
        meteredFn.callBytes(inputDirect, outputDirect);
        return outputDirect.getLong(0) ^ outputDirect.getLong(8);
    }

    @Benchmark
    public long wasmCoreUnlimitedFuel() {
        inputDirect.position(0).limit(32);
        outputDirect.position(0).limit(16);
        fastFn.callBytes(inputDirect, outputDirect);
        return outputDirect.getLong(0) ^ outputDirect.getLong(8);
    }
}
