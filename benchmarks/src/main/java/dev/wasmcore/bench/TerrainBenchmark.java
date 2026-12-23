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
import java.util.Comparator;
import java.util.concurrent.TimeUnit;
import java.util.stream.Stream;

/**
 * Apples-to-apples JMH benchmark comparing Pure Java against WasmCore (Rust/WASM)
 * for 3D multi-octave terrain + cave density generation of a full 16x256x16 chunk.
 */
@BenchmarkMode(Mode.AverageTime)
@OutputTimeUnit(TimeUnit.MILLISECONDS)
@State(Scope.Thread)
public class TerrainBenchmark {

    private static final long SEED = 0xCAFE_BABE_1234_5678L;

    private byte[] wasmBytes;
    private WasmModule module;
    private WasmModule unlimitedModule;
    private WasmFunction unlimitedGenerateChunk;
    private WasmModuleOptions coldOptions;
    private WasmModuleOptions cachedOptions;
    private Path cacheDir;

    private byte[] javaOut;
    private byte[] wasmInput;
    private ByteBuffer directIn;
    private ByteBuffer directOut;
    private int chunkCounter;

    @Setup(Level.Trial)
    public void setup() throws IOException {
        String wasmProp = System.getProperty("wasmcore.bench.terrain.wasm");
        if (wasmProp == null || wasmProp.isBlank()) {
            throw new IllegalStateException("System property wasmcore.bench.terrain.wasm is not set");
        }
        wasmBytes = Files.readAllBytes(Path.of(wasmProp));
        coldOptions = WasmModuleOptions.defaults().withFuelLimit(500_000_000L);
        cacheDir = Files.createTempDirectory("wasmcore-jmh-aot-cache");
        cachedOptions = coldOptions.withCacheDirectory(cacheDir);

        module = WasmCore.loadModule(wasmBytes, coldOptions);
        unlimitedModule = WasmCore.loadModule(wasmBytes, WasmModuleOptions.defaults().withUnlimitedFuel());
        unlimitedGenerateChunk = unlimitedModule.resolveFunction("generate_chunk");
        // Warm the AOT cache entry before wasmCoreCachedLoad runs.
        try (WasmModule warmup = WasmCore.loadModule(wasmBytes, cachedOptions)) {
            warmup.lastConsumedFuel();
        }

        javaOut = new byte[TerrainGenerator.CHUNK_VOLUME];
        wasmInput = new byte[16];
        directIn = ByteBuffer.allocateDirect(16).order(ByteOrder.LITTLE_ENDIAN);
        directOut = ByteBuffer.allocateDirect(TerrainGenerator.CHUNK_VOLUME);
    }

    @TearDown(Level.Trial)
    public void teardown() throws IOException {
        if (unlimitedModule != null && !unlimitedModule.isClosed()) {
            unlimitedModule.close();
        }
        if (module != null && !module.isClosed()) {
            module.close();
        }
        if (cacheDir != null && Files.exists(cacheDir)) {
            try (Stream<Path> paths = Files.walk(cacheDir)) {
                paths.sorted(Comparator.reverseOrder()).forEach(path -> {
                    try {
                        Files.deleteIfExists(path);
                    } catch (IOException ignored) {
                    }
                });
            }
        }
    }

    @Benchmark
    public byte[] javaIdiomatic() {
        int cx = chunkCounter++;
        return TerrainGenerator.generateIdiomatic(SEED, cx, cx ^ 0x5A);
    }

    @Benchmark
    public byte[] javaOptimized() {
        int cx = chunkCounter++;
        TerrainGenerator.generateOptimized(SEED, cx, cx ^ 0x5A, javaOut);
        return javaOut;
    }

    @Benchmark
    public byte[] wasmCoreByteArray() {
        int cx = chunkCounter++;
        TerrainGenerator.writeInput(SEED, cx, cx ^ 0x5A, wasmInput);
        return module.callBytes("generate_chunk", wasmInput);
    }

    @Benchmark
    public int wasmCoreDirectBuffer() {
        int cx = chunkCounter++;
        TerrainGenerator.writeInput(SEED, cx, cx ^ 0x5A, directIn);
        directOut.clear();
        int written = module.callBytes("generate_chunk", directIn, directOut);
        return written ^ directOut.get(0) ^ directOut.get(written - 1);
    }

    @Benchmark
    public int wasmCoreUnlimitedFuel() {
        int cx = chunkCounter++;
        TerrainGenerator.writeInput(SEED, cx, cx ^ 0x5A, directIn);
        directOut.clear();
        int written = unlimitedGenerateChunk.callBytes(directIn, directOut);
        return written ^ directOut.get(0) ^ directOut.get(written - 1);
    }

    @Benchmark
    public long wasmCoreColdLoad() {
        try (WasmModule m = WasmCore.loadModule(wasmBytes, coldOptions)) {
            return m.handle();
        }
    }

    @Benchmark
    public long wasmCoreCachedLoad() {
        try (WasmModule m = WasmCore.loadModule(wasmBytes, cachedOptions)) {
            return m.handle();
        }
    }
}
