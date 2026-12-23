package dev.wasmcore;

import java.time.Duration;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.List;
import java.util.Objects;
import java.util.Optional;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Consumer;
import java.util.function.Function;

/**
 * Lightweight, thread-safe, LIFO pool of independent {@link WasmModule} instances backed
 * by a shared {@link CompiledModule}.
 *
 * <p>A single {@link WasmModule} serializes concurrent calls on its instance lock. For
 * multi-threaded workloads such as Minecraft chunk generation or async worker tasks,
 * borrow instances through {@link #withModule(Function)},
 * {@link #withModule(Duration, Function)}, {@link #tryWithModule(Function)}, or
 * {@link #withModuleVoid(Consumer)}:
 * <pre>{@code
 * WasmModuleOptions options = WasmModuleOptions.trustedCompute();
 * try (CompiledModule compiled = WasmCore.compileResource(loader, "assets/mymod/wasm/gen.wasm", options);
 *      WasmModulePool pool = WasmModulePool.create(compiled, options, 4)) {
 *     pool.prewarm(4);
 *     int value = pool.withModule(mod -> mod.callInt("compute", x, z));
 * }
 * }</pre>
 *
 * <p>Idle instances are returned in <strong>LIFO</strong> order to keep linear memory
 * warm in CPU caches. New instances are created outside the pool lock. Closing the pool
 * immediately rejects new borrows with {@link IllegalStateException}, wakes all blocked
 * waiters, closes every idle instance, and closes any in-flight instances automatically
 * when their owning task returns.
 *
 * <p>Re-entrant borrowing from the same pool on the same thread is rejected with
 * {@link IllegalStateException} to prevent self-deadlock when {@code maxInstances} is
 * exhausted.
 */
public final class WasmModulePool implements AutoCloseable {

    /** Sensible default pool cap derived from available CPU cores. */
    private static final int DEFAULT_MAX_INSTANCES =
            Math.max(1, Math.min(8, Runtime.getRuntime().availableProcessors()));

    private final CompiledModule compiled;
    private final WasmModuleOptions options;
    private final int maxInstances;

    private final ReentrantLock lock = new ReentrantLock();
    private final Condition available = lock.newCondition();
    private final Deque<WasmModule> idle = new ArrayDeque<>();
    private final ThreadLocal<Integer> leaseDepth = ThreadLocal.withInitial(() -> 0);

    private int totalCreated;
    private boolean closed;

    private WasmModulePool(CompiledModule compiled, WasmModuleOptions options, int maxInstances) {
        this.compiled = Objects.requireNonNull(compiled, "compiled");
        this.options = Objects.requireNonNull(options, "options");
        if (maxInstances <= 0) {
            throw new IllegalArgumentException("maxInstances must be positive, got " + maxInstances);
        }
        this.maxInstances = maxInstances;
    }

    /**
     * Creates a pool with a default instance cap of {@code min(8, availableProcessors)}.
     *
     * @param compiled compiled module shared across pooled instances
     * @param options  options applied to every instantiated module
     * @return a new module pool owned by the caller
     * @throws NullPointerException if {@code compiled} or {@code options} is {@code null}
     */
    public static WasmModulePool create(CompiledModule compiled, WasmModuleOptions options) {
        return new WasmModulePool(compiled, options, DEFAULT_MAX_INSTANCES);
    }

    /**
     * Creates a pool allowing up to {@code maxInstances} concurrent module instances.
     *
     * @param compiled     compiled module shared across pooled instances
     * @param options      options applied to every instantiated module
     * @param maxInstances positive maximum number of live instances
     * @return a new module pool owned by the caller
     * @throws NullPointerException     if {@code compiled} or {@code options} is {@code null}
     * @throws IllegalArgumentException if {@code maxInstances} is zero or negative
     */
    public static WasmModulePool create(
            CompiledModule compiled,
            WasmModuleOptions options,
            int maxInstances) {
        return new WasmModulePool(compiled, options, maxInstances);
    }

    /**
     * Eagerly instantiates up to {@code min(count, maxInstances)} idle modules outside
     * the pool lock so the first wave of worker calls incurs no instantiation latency.
     *
     * @param count number of instances to pre-warm (clamped to {@link #maxInstances()})
     * @throws IllegalArgumentException if {@code count} is negative
     * @throws IllegalStateException    if the pool is closed
     */
    public void prewarm(int count) {
        if (count < 0) {
            throw new IllegalArgumentException("prewarm count must not be negative, got " + count);
        }
        int toCreate;
        lock.lock();
        try {
            if (closed) {
                throw new IllegalStateException("WasmModulePool is closed");
            }
            int target = Math.min(count, maxInstances);
            toCreate = Math.max(0, target - totalCreated);
            totalCreated += toCreate;
        } finally {
            lock.unlock();
        }
        List<WasmModule> created = new ArrayList<>(toCreate);
        int failed = 0;
        try {
            for (int i = 0; i < toCreate; i++) {
                created.add(compiled.newInstance(options));
            }
        } catch (Throwable t) {
            failed = toCreate - created.size();
            for (WasmModule mod : created) {
                mod.close();
            }
            lock.lock();
            try {
                totalCreated -= toCreate;
                available.signalAll();
            } finally {
                lock.unlock();
            }
            throw t;
        }
        if (failed > 0 || !created.isEmpty()) {
            for (WasmModule mod : created) {
                releaseWithoutLease(mod);
            }
        }
    }

    /**
     * Borrows an idle module instance (creating one if below {@link #maxInstances()}),
     * runs {@code task}, and always returns the instance to the pool.
     *
     * @param task callback executed with the borrowed module
     * @param <T>  task return type
     * @return the value returned by {@code task}
     * @throws NullPointerException  if {@code task} is {@code null}
     * @throws IllegalStateException if the pool is closed, closed while waiting, or re-entered on the same thread
     */
    public <T> T withModule(Function<WasmModule, T> task) {
        Objects.requireNonNull(task, "task");
        WasmModule module = borrow(-1L);
        return executeWithLease(module, task);
    }

    /**
     * Borrows an idle module instance waiting at most {@code timeout}, runs {@code task},
     * and always returns the instance to the pool.
     *
     * @param timeout maximum duration to wait for an available instance
     * @param task    callback executed with the borrowed module
     * @param <T>     task return type
     * @return the value returned by {@code task}
     * @throws NullPointerException     if {@code timeout} or {@code task} is {@code null}
     * @throws IllegalArgumentException if {@code timeout} is negative
     * @throws IllegalStateException    if the pool is closed, timed out waiting, or re-entered on the same thread
     */
    public <T> T withModule(Duration timeout, Function<WasmModule, T> task) {
        Objects.requireNonNull(timeout, "timeout");
        Objects.requireNonNull(task, "task");
        if (timeout.isNegative()) {
            throw new IllegalArgumentException("timeout must not be negative, got " + timeout);
        }
        long nanos;
        try {
            nanos = timeout.toNanos();
        } catch (ArithmeticException overflow) {
            nanos = Long.MAX_VALUE;
        }
        WasmModule module = borrow(nanos);
        return executeWithLease(module, task);
    }

    /**
     * Attempts to borrow an idle module instance (or create one if below
     * {@link #maxInstances()}) without blocking.
     *
     * @param task callback executed if an instance is immediately available
     * @param <T>  task return type
     * @return {@link Optional#ofNullable} of the task result, or {@link Optional#empty()}
     *         if all instances are currently busy
     * @throws NullPointerException  if {@code task} is {@code null}
     * @throws IllegalStateException if the pool is closed or re-entered on the same thread
     */
    public <T> Optional<T> tryWithModule(Function<WasmModule, T> task) {
        Objects.requireNonNull(task, "task");
        checkNotReentrant();
        WasmModule module = tryBorrow();
        if (module == null) {
            return Optional.empty();
        }
        return Optional.ofNullable(executeWithLease(module, task));
    }

    /**
     * Borrows an idle module instance, executes {@code task}, and always returns the
     * instance to the pool.
     *
     * @param task callback executed with the borrowed module
     * @throws NullPointerException  if {@code task} is {@code null}
     * @throws IllegalStateException if the pool is closed, closed while waiting, or re-entered on the same thread
     */
    public void withModuleVoid(Consumer<WasmModule> task) {
        Objects.requireNonNull(task, "task");
        withModule(module -> {
            task.accept(module);
            return null;
        });
    }

    /**
     * Returns the maximum number of instances this pool may create.
     *
     * @return positive instance cap
     */
    public int maxInstances() {
        return maxInstances;
    }

    /**
     * Returns whether this pool has been closed.
     *
     * @return {@code true} after {@link #close()} has been called
     */
    public boolean isClosed() {
        lock.lock();
        try {
            return closed;
        } finally {
            lock.unlock();
        }
    }

    private <T> T executeWithLease(WasmModule module, Function<WasmModule, T> task) {
        leaseDepth.set(leaseDepth.get() + 1);
        try {
            return task.apply(module);
        } finally {
            int next = leaseDepth.get() - 1;
            if (next <= 0) {
                leaseDepth.remove();
            } else {
                leaseDepth.set(next);
            }
            releaseWithoutLease(module);
        }
    }

    private void checkNotReentrant() {
        if (leaseDepth.get() > 0) {
            throw new IllegalStateException(
                    "Re-entrant borrow from the same WasmModulePool on this thread is not supported");
        }
    }

    private WasmModule tryBorrow() {
        boolean shouldCreate = false;
        lock.lock();
        try {
            if (closed) {
                throw new IllegalStateException("WasmModulePool is closed");
            }
            WasmModule existing = idle.pollFirst();
            if (existing != null) {
                return existing;
            }
            if (totalCreated < maxInstances) {
                totalCreated++;
                shouldCreate = true;
            } else {
                return null;
            }
        } finally {
            lock.unlock();
        }
        return shouldCreate ? instantiateOutsideLock() : null;
    }

    private WasmModule borrow(long timeoutNanos) {
        checkNotReentrant();
        boolean shouldCreate = false;
        long remaining = timeoutNanos;
        lock.lock();
        try {
            while (true) {
                if (closed) {
                    throw new IllegalStateException("WasmModulePool is closed");
                }
                WasmModule existing = idle.pollFirst();
                if (existing != null) {
                    return existing;
                }
                if (totalCreated < maxInstances) {
                    totalCreated++;
                    shouldCreate = true;
                    break;
                }
                if (timeoutNanos >= 0 && remaining <= 0) {
                    throw new IllegalStateException(
                            "Timed out waiting for an available WasmModule from pool (maxInstances="
                                    + maxInstances + ")");
                }
                try {
                    if (timeoutNanos < 0) {
                        available.await();
                    } else {
                        remaining = available.awaitNanos(remaining);
                    }
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new IllegalStateException("Interrupted while waiting for a pooled WasmModule", e);
                }
            }
        } finally {
            lock.unlock();
        }

        if (shouldCreate) {
            return instantiateOutsideLock();
        }
        throw new IllegalStateException("Unreachable pool state");
    }

    private WasmModule instantiateOutsideLock() {
        try {
            return compiled.newInstance(options);
        } catch (Throwable t) {
            lock.lock();
            try {
                totalCreated--;
                available.signal();
            } finally {
                lock.unlock();
            }
            throw t;
        }
    }

    private void releaseWithoutLease(WasmModule module) {
        boolean closeModule = false;
        lock.lock();
        try {
            if (closed || module.isClosed()) {
                totalCreated--;
                closeModule = !module.isClosed();
            } else {
                idle.addFirst(module);
                available.signal();
            }
        } finally {
            lock.unlock();
        }
        if (closeModule) {
            module.close();
        }
    }

    /**
     * Closes the pool, rejecting all subsequent borrows with {@link IllegalStateException},
     * waking all blocked waiters, and closing every idle instance immediately. Any
     * instances currently in use are closed as soon as their owning call returns.
     */
    @Override
    public void close() {
        Deque<WasmModule> toClose;
        lock.lock();
        try {
            if (closed) {
                return;
            }
            closed = true;
            toClose = new ArrayDeque<>(idle);
            idle.clear();
            totalCreated -= toClose.size();
            available.signalAll();
        } finally {
            lock.unlock();
        }
        RuntimeException firstError = null;
        for (WasmModule module : toClose) {
            try {
                module.close();
            } catch (RuntimeException e) {
                if (firstError == null) {
                    firstError = e;
                } else {
                    firstError.addSuppressed(e);
                }
            }
        }
        if (firstError != null) {
            throw firstError;
        }
    }
}
