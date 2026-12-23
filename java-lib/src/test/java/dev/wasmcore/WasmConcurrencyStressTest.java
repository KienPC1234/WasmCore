package dev.wasmcore;

import org.junit.jupiter.api.Test;

import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.Optional;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WasmConcurrencyStressTest {

    private static final byte[] WORK_WAT = """
            (module
              (func (export "work") (param $n i32) (result i32)
                (local $i i32)
                (local $acc i32)
                (local.set $i (i32.const 0))
                (local.set $acc (i32.const 0))
                (loop $l
                  (local.set $acc (i32.add (local.get $acc) (local.get $i)))
                  (local.set $i (i32.add (local.get $i) (i32.const 1)))
                  (br_if $l (i32.lt_u (local.get $i) (local.get $n))))
                (local.get $acc)))
            """.getBytes(StandardCharsets.UTF_8);

    @Test
    void poolSupportsPrewarmLifoTryAndTimedBorrow() throws Exception {
        try (CompiledModule compiled = WasmCore.compileModule(WORK_WAT);
             WasmModulePool pool = WasmModulePool.create(compiled, WasmModuleOptions.trustedCompute(), 2)) {
            pool.prewarm(2);

            long firstHandle = pool.withModule(WasmModule::handle);
            long secondHandle = pool.withModule(WasmModule::handle);
            assertEquals(firstHandle, secondHandle, "LIFO borrow should reuse the most recently released instance");

            CountDownLatch held = new CountDownLatch(2);
            CountDownLatch release = new CountDownLatch(1);
            try (ExecutorService exec = Executors.newFixedThreadPool(2)) {
                Future<?> f1 = exec.submit(() -> pool.withModuleVoid(mod -> {
                    held.countDown();
                    await(release);
                }));
                Future<?> f2 = exec.submit(() -> pool.withModuleVoid(mod -> {
                    held.countDown();
                    await(release);
                }));
                assertTrue(held.await(2, TimeUnit.SECONDS));

                Optional<Integer> nonBlocking = pool.tryWithModule(mod -> mod.callInt("work", 10));
                assertFalse(nonBlocking.isPresent(), "tryWithModule must return empty when pool is exhausted");

                assertThrows(IllegalStateException.class,
                        () -> pool.withModule(Duration.ofMillis(30), mod -> mod.callInt("work", 10)));

                release.countDown();
                f1.get(5, TimeUnit.SECONDS);
                f2.get(5, TimeUnit.SECONDS);
            }
        }
    }

    @Test
    void poolRejectsReentrantBorrowOnSameThread() {
        try (CompiledModule compiled = WasmCore.compileModule(WORK_WAT);
             WasmModulePool pool = WasmModulePool.create(compiled, WasmModuleOptions.trustedCompute(), 1)) {
            assertThrows(IllegalStateException.class,
                    () -> pool.withModule(outer -> pool.withModule(inner -> inner.callInt("work", 5))));
        }
    }

    @Test
    void poolCloseWakesWaitersAndClosesInFlightLeaseOnReturn() throws Exception {
        try (CompiledModule compiled = WasmCore.compileModule(WORK_WAT);
             WasmModulePool pool = WasmModulePool.create(compiled, WasmModuleOptions.trustedCompute(), 1)) {
            CountDownLatch inside = new CountDownLatch(1);
            CountDownLatch finishLease = new CountDownLatch(1);
            AtomicReference<WasmModule> leasedRef = new AtomicReference<>();

            try (ExecutorService exec = Executors.newFixedThreadPool(2)) {
                Future<Integer> holder = exec.submit(() -> pool.withModule(mod -> {
                    leasedRef.set(mod);
                    inside.countDown();
                    await(finishLease);
                    return mod.callInt("work", 10);
                }));
                assertTrue(inside.await(2, TimeUnit.SECONDS));

                Future<?> waiter = exec.submit(() ->
                        assertThrows(IllegalStateException.class,
                                () -> pool.withModule(mod -> mod.callInt("work", 10))));
                Thread.sleep(30);

                pool.close();
                waiter.get(2, TimeUnit.SECONDS);

                finishLease.countDown();
                assertEquals(45, holder.get(5, TimeUnit.SECONDS));
                assertTrue(leasedRef.get().isClosed(), "in-flight lease must close upon return after pool.close()");
            }
        }
    }

    @Test
    void poolScalesAcrossWorkerThreads() throws Exception {
        int maxThreads = Math.max(1, Math.min(4, Runtime.getRuntime().availableProcessors()));
        int[] threadCounts = maxThreads >= 4 ? new int[]{1, 2, 4} : new int[]{1, maxThreads};
        int iterationsPerTask = 200_000;
        int totalTasks = 16;

        try (CompiledModule compiled = WasmCore.compileModule(WORK_WAT)) {
            for (int threads : threadCounts) {
                try (WasmModulePool pool = WasmModulePool.create(
                        compiled, WasmModuleOptions.trustedCompute(), threads);
                     ExecutorService exec = Executors.newFixedThreadPool(threads)) {
                    pool.prewarm(threads);
                    long startNs = System.nanoTime();
                    List<Future<Integer>> futures = new ArrayList<>(totalTasks);
                    for (int i = 0; i < totalTasks; i++) {
                        futures.add(exec.submit(() ->
                                pool.withModule(mod -> mod.callInt("work", iterationsPerTask))));
                    }
                    for (Future<Integer> future : futures) {
                        future.get(15, TimeUnit.SECONDS);
                    }
                    double elapsedMs = (System.nanoTime() - startNs) / 1_000_000.0;
                    System.out.printf("WasmModulePool scaling: threads=%d, tasks=%d, elapsed=%.2f ms%n",
                            threads, totalTasks, elapsedMs);
                }
            }
        }
    }

    private static void await(CountDownLatch latch) {
        try {
            latch.await(5, TimeUnit.SECONDS);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }
}
