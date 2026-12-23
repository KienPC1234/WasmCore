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

    private static final int SEED = 42;
    private static final int SX = 1, SY = 1, SZ = 1;
    private static final int GX = 30, GY = 14, GZ = 30;
    private static final int RUNS = 16;

    private PathfindingGenerator.Scratch scratch;
    private WasmModule meteredModule;
    private WasmModule fastModule;
    private WasmFunction meteredFn;
    private WasmFunction fastFn;
    private ByteBuffer inputDirect;
    private ByteBuffer outputDirect;

    @Setup(Level.Trial)
    public void setup() throws IOException {
        Path wasmPath = Path.of(System.getProperty("wasmcore.bench.pathfind.wasm"));
        byte[] wasmBytes = Files.readAllBytes(wasmPath);

        scratch = new PathfindingGenerator.Scratch();
        meteredModule = WasmCore.loadModule(wasmBytes,
                WasmModuleOptions.defaults().withFuelLimit(500_000_000L));
        fastModule = WasmCore.loadModule(wasmBytes, WasmModuleOptions.trustedCompute());
        meteredFn = meteredModule.resolveFunction("solve_astar_batch");
        fastFn = fastModule.resolveFunction("solve_astar_batch");

        inputDirect = ByteBuffer.allocateDirect(32).order(ByteOrder.LITTLE_ENDIAN);
        inputDirect.putInt(0, SEED);
        inputDirect.putInt(4, SX);
        inputDirect.putInt(8, SY);
        inputDirect.putInt(12, SZ);
        inputDirect.putInt(16, GX);
        inputDirect.putInt(20, GY);
        inputDirect.putInt(24, GZ);
        inputDirect.putInt(28, RUNS);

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
                PathfindingGenerator.solveIdiomatic(SEED, SX, SY, SZ, GX, GY, GZ, RUNS);
        return r.totalCost() ^ r.totalExpanded();
    }

    @Benchmark
    public long javaOptimized() {
        PathfindingGenerator.Result r =
                PathfindingGenerator.solveOptimized(scratch, SEED, SX, SY, SZ, GX, GY, GZ, RUNS);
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
