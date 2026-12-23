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

import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.TimeUnit;

/**
 * Isolates JNI + Wasmtime call and buffer transfer overhead on a minimal guest module.
 */
@BenchmarkMode(Mode.AverageTime)
@OutputTimeUnit(TimeUnit.MICROSECONDS)
@State(Scope.Thread)
public class OverheadBenchmark {

    private static final byte[] MINIMAL_WAT = """
            (module
              (memory (export "memory") 4)
              (func (export "add") (param i32 i32) (result i32)
                local.get 0
                local.get 1
                i32.add)
              (func (export "wasmcore_alloc") (param i32) (result i32)
                i32.const 1024)
              (func (export "echo") (param $ptr i32) (param $len i32) (result i64)
                (i64.or
                  (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
                  (i64.extend_i32_u (local.get $len)))))
            """.getBytes(StandardCharsets.UTF_8);

    private WasmModule fastModule;
    private WasmModule meteredModule;
    private WasmFunction fastAdd;
    private WasmFunction meteredAdd;
    private WasmFunction fastEcho;

    private int argA;
    private int argB;

    private byte[] arr64;
    private byte[] arr4k;
    private byte[] arr64k;
    private ByteBuffer dirIn64, dirOut64;
    private ByteBuffer dirIn4k, dirOut4k;
    private ByteBuffer dirIn64k, dirOut64k;

    @Setup(Level.Trial)
    public void setup() {
        argA = 17;
        argB = 25;
        fastModule = WasmCore.loadModule(MINIMAL_WAT, WasmModuleOptions.trustedCompute());
        meteredModule = WasmCore.loadModule(MINIMAL_WAT, WasmModuleOptions.defaults());
        fastAdd = fastModule.resolveFunction("add");
        meteredAdd = meteredModule.resolveFunction("add");
        fastEcho = fastModule.resolveFunction("echo");

        arr64 = filled(64);
        arr4k = filled(4096);
        arr64k = filled(65536);

        dirIn64 = directOf(arr64);
        dirOut64 = ByteBuffer.allocateDirect(64);
        dirIn4k = directOf(arr4k);
        dirOut4k = ByteBuffer.allocateDirect(4096);
        dirIn64k = directOf(arr64k);
        dirOut64k = ByteBuffer.allocateDirect(65536);
    }

    private static byte[] filled(int size) {
        byte[] a = new byte[size];
        for (int i = 0; i < size; i++) {
            a[i] = (byte) (i * 31 + 7);
        }
        return a;
    }

    private static ByteBuffer directOf(byte[] data) {
        ByteBuffer buf = ByteBuffer.allocateDirect(data.length);
        buf.put(data).flip();
        return buf;
    }

    @TearDown(Level.Trial)
    public void tearDown() {
        if (fastModule != null) {
            fastModule.close();
        }
        if (meteredModule != null) {
            meteredModule.close();
        }
    }

    @Benchmark
    public int callIntResolvedFast() {
        return fastAdd.callInt(argA++, argB);
    }

    @Benchmark
    public int callIntResolvedMetered() {
        return meteredAdd.callInt(argA++, argB);
    }

    @Benchmark
    public int callIntGenericFast() {
        Object[] res = fastModule.call("add", argA++, argB);
        return (Integer) res[0];
    }

    @Benchmark
    public byte[] roundTripByteArray64B() {
        return fastEcho.callBytes(arr64);
    }

    @Benchmark
    public int roundTripDirectBuffer64B() {
        dirIn64.position(0).limit(64);
        dirOut64.clear();
        int n = fastEcho.callBytes(dirIn64, dirOut64);
        return n ^ dirOut64.get(0);
    }

    @Benchmark
    public byte[] roundTripByteArray4KiB() {
        return fastEcho.callBytes(arr4k);
    }

    @Benchmark
    public int roundTripDirectBuffer4KiB() {
        dirIn4k.position(0).limit(4096);
        dirOut4k.clear();
        int n = fastEcho.callBytes(dirIn4k, dirOut4k);
        return n ^ dirOut4k.get(0);
    }

    @Benchmark
    public byte[] roundTripByteArray64KiB() {
        return fastEcho.callBytes(arr64k);
    }

    @Benchmark
    public int roundTripDirectBuffer64KiB() {
        dirIn64k.position(0).limit(65536);
        dirOut64k.clear();
        int n = fastEcho.callBytes(dirIn64k, dirOut64k);
        return n ^ dirOut64k.get(0);
    }
}
