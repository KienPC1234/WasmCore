package dev.wasmcore.bench;

import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.PriorityQueue;

/**
 * Pure Java reference implementations of the exact same 3D voxel A* pathfinding
 * benchmark implemented in {@code benchmarks/pathfind-wasm/src/lib.rs}.
 */
public final class PathfindingGenerator {

    public static final int W = 32;
    public static final int H = 16;
    public static final int D = 32;
    public static final int TOTAL = W * H * D;

    private static final int[] DX = {1, -1, 0, 0, 0, 0};
    private static final int[] DY = {0, 0, 1, -1, 0, 0};
    private static final int[] DZ = {0, 0, 0, 0, 1, -1};

    private PathfindingGenerator() {
    }

    public record Result(long totalCost, long totalExpanded) {
    }

    static int cellIndex(int x, int y, int z) {
        return (y * D + z) * W + x;
    }

    static int mix32(int x) {
        x ^= x >>> 16;
        x *= 0x7feb_352d;
        x ^= x >>> 15;
        x *= 0x846c_a68b;
        x ^= x >>> 16;
        return x;
    }

    static int manhattan(int x, int y, int z, int gx, int gy, int gz) {
        return Math.abs(x - gx) + Math.abs(y - gy) + Math.abs(z - gz);
    }

    static void generateMaze(byte[] solid, int seed, int sx, int sy, int sz, int gx, int gy, int gz) {
        for (int y = 0; y < H; y++) {
            for (int z = 0; z < D; z++) {
                for (int x = 0; x < W; x++) {
                    int h = seed
                            + x * 374_761_393
                            + y * 668_265_263
                            + z * 2_147_483_647;
                    h = mix32(h);

                    boolean wallX = (x == 8 && z < 26) || (x == 16 && z > 5) || (x == 24 && z < 26);
                    boolean ceilingGap = (y % 4 == 0) && ((x + z) % 7 != 0);
                    boolean randomRock = (h & 31) < 11;
                    solid[cellIndex(x, y, z)] = (byte) (((wallX && ceilingGap) || randomRock) ? 1 : 0);
                }
            }
        }
        if (sx >= 0 && sx < W && sy >= 0 && sy < H && sz >= 0 && sz < D) {
            solid[cellIndex(sx, sy, sz)] = 0;
        }
        if (gx >= 0 && gx < W && gy >= 0 && gy < H && gz >= 0 && gz < D) {
            solid[cellIndex(gx, gy, gz)] = 0;
        }
    }

    /**
     * Idiomatic Java A* using {@link PriorityQueue}, {@link HashMap}, and {@link HashSet}
     * with boxed coordinates/scores (typical mod code).
     */
    public static Result solveIdiomatic(int seed, int sx, int sy, int sz, int gx, int gy, int gz, int runs) {
        record Node(int idx, int f) implements Comparable<Node> {
            @Override
            public int compareTo(Node o) {
                int cmp = Integer.compare(this.f, o.f);
                return cmp != 0 ? cmp : Integer.compare(this.idx, o.idx);
            }
        }

        byte[] solid = new byte[TOTAL];
        long totalCost = 0;
        long totalExpanded = 0;

        for (int run = 0; run < runs; run++) {
            generateMaze(solid, seed + run * 1013, sx, sy, sz, gx, gy, gz);
            PriorityQueue<Node> open = new PriorityQueue<>();
            HashMap<Integer, Integer> gScore = new HashMap<>();
            HashSet<Integer> closed = new HashSet<>();

            int startIdx = cellIndex(sx, sy, sz);
            int goalIdx = cellIndex(gx, gy, gz);
            gScore.put(startIdx, 0);
            open.add(new Node(startIdx, manhattan(sx, sy, sz, gx, gy, gz)));

            long cost = -1;
            long expanded = 0;
            while (!open.isEmpty()) {
                Node cur = open.poll();
                if (!closed.add(cur.idx)) {
                    continue;
                }
                expanded++;
                if (cur.idx == goalIdx) {
                    cost = gScore.get(cur.idx);
                    break;
                }
                int x = cur.idx % W;
                int rem = cur.idx / W;
                int z = rem % D;
                int y = rem / D;
                int curG = gScore.get(cur.idx);

                for (int d = 0; d < 6; d++) {
                    int nx = x + DX[d];
                    int ny = y + DY[d];
                    int nz = z + DZ[d];
                    if (nx < 0 || nx >= W || ny < 0 || ny >= H || nz < 0 || nz >= D) {
                        continue;
                    }
                    int nIdx = cellIndex(nx, ny, nz);
                    if (solid[nIdx] != 0 || closed.contains(nIdx)) {
                        continue;
                    }
                    int tentativeG = curG + 1;
                    Integer existing = gScore.get(nIdx);
                    if (existing == null || tentativeG < existing) {
                        gScore.put(nIdx, tentativeG);
                        open.add(new Node(nIdx, tentativeG + manhattan(nx, ny, nz, gx, gy, gz)));
                    }
                }
            }
            totalCost += cost;
            totalExpanded += expanded;
        }
        return new Result(totalCost, totalExpanded);
    }

    /** Zero-allocation scratch state mirroring the Rust guest implementation. */
    public static final class Scratch {
        private final byte[] solid = new byte[TOTAL];
        private final int[] gScore = new int[TOTAL];
        private final int[] seenStamp = new int[TOTAL];
        private final int[] closedStamp = new int[TOTAL];
        private int[] heapIdx = new int[4096];
        private int[] heapF = new int[4096];
        private int heapSize;
        private int stamp = 1;

        private int nextStamp() {
            stamp++;
            if (stamp == 0) {
                Arrays.fill(seenStamp, 0);
                Arrays.fill(closedStamp, 0);
                stamp = 1;
            }
            return stamp;
        }

        private void push(int idx, int f) {
            if (heapSize == heapIdx.length) {
                int newCap = heapIdx.length << 1;
                heapIdx = Arrays.copyOf(heapIdx, newCap);
                heapF = Arrays.copyOf(heapF, newCap);
            }
            int pos = heapSize++;
            while (pos > 0) {
                int parent = (pos - 1) >>> 1;
                int pf = heapF[parent];
                int pidx = heapIdx[parent];
                if (Integer.compareUnsigned(f, pf) < 0
                        || (f == pf && Integer.compareUnsigned(idx, pidx) < 0)) {
                    heapF[pos] = pf;
                    heapIdx[pos] = pidx;
                    pos = parent;
                } else {
                    break;
                }
            }
            heapF[pos] = f;
            heapIdx[pos] = idx;
        }

        private int popIdx() {
            int top = heapIdx[0];
            int last = --heapSize;
            int lastIdx = heapIdx[last];
            int lastF = heapF[last];
            if (last > 0) {
                int pos = 0;
                while (true) {
                    int left = (pos << 1) + 1;
                    if (left >= last) {
                        break;
                    }
                    int right = left + 1;
                    int best = left;
                    int bf = heapF[left];
                    int bidx = heapIdx[left];
                    if (right < last) {
                        int rf = heapF[right];
                        int ridx = heapIdx[right];
                        if (Integer.compareUnsigned(rf, bf) < 0
                                || (rf == bf && Integer.compareUnsigned(ridx, bidx) < 0)) {
                            best = right;
                            bf = rf;
                            bidx = ridx;
                        }
                    }
                    if (Integer.compareUnsigned(bf, lastF) < 0
                            || (bf == lastF && Integer.compareUnsigned(bidx, lastIdx) < 0)) {
                        heapF[pos] = bf;
                        heapIdx[pos] = bidx;
                        pos = best;
                    } else {
                        break;
                    }
                }
                heapF[pos] = lastF;
                heapIdx[pos] = lastIdx;
            }
            return top;
        }
    }

    /** Zero-allocation flat-array A* matching the exact Rust/WASM algorithm. */
    public static Result solveOptimized(
            Scratch scratch, int seed, int sx, int sy, int sz, int gx, int gy, int gz, int runs) {
        long totalCost = 0;
        long totalExpanded = 0;
        int startIdx = cellIndex(sx, sy, sz);
        int goalIdx = cellIndex(gx, gy, gz);

        for (int run = 0; run < runs; run++) {
            generateMaze(scratch.solid, seed + run * 1013, sx, sy, sz, gx, gy, gz);
            int st = scratch.nextStamp();
            scratch.heapSize = 0;

            scratch.seenStamp[startIdx] = st;
            scratch.gScore[startIdx] = 0;
            scratch.push(startIdx, manhattan(sx, sy, sz, gx, gy, gz));

            long cost = -1;
            long expanded = 0;
            while (scratch.heapSize > 0) {
                int cur = scratch.popIdx();
                if (scratch.closedStamp[cur] == st) {
                    continue;
                }
                scratch.closedStamp[cur] = st;
                expanded++;
                if (cur == goalIdx) {
                    cost = scratch.gScore[cur];
                    break;
                }
                int x = cur % W;
                int rem = cur / W;
                int z = rem % D;
                int y = rem / D;
                int curG = scratch.gScore[cur];

                for (int d = 0; d < 6; d++) {
                    int nx = x + DX[d];
                    int ny = y + DY[d];
                    int nz = z + DZ[d];
                    if (nx < 0 || nx >= W || ny < 0 || ny >= H || nz < 0 || nz >= D) {
                        continue;
                    }
                    int nu = cellIndex(nx, ny, nz);
                    if (scratch.solid[nu] != 0 || scratch.closedStamp[nu] == st) {
                        continue;
                    }
                    int tentativeG = curG + 1;
                    if (scratch.seenStamp[nu] != st || tentativeG < scratch.gScore[nu]) {
                        scratch.seenStamp[nu] = st;
                        scratch.gScore[nu] = tentativeG;
                        scratch.push(nu, tentativeG + manhattan(nx, ny, nz, gx, gy, gz));
                    }
                }
            }
            totalCost += cost;
            totalExpanded += expanded;
        }
        return new Result(totalCost, totalExpanded);
    }
}
