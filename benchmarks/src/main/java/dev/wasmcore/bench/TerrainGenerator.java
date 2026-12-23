package dev.wasmcore.bench;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;

/**
 * Pure Java implementations of the exact 3D multi-octave terrain + cave density
 * generator matching {@code benchmarks/terrain-wasm/src/lib.rs} bit-for-bit.
 */
public final class TerrainGenerator {

    public static final int CHUNK_X = 16;
    public static final int CHUNK_Y = 256;
    public static final int CHUNK_Z = 16;
    public static final int CHUNK_VOLUME = CHUNK_X * CHUNK_Y * CHUNK_Z; // 65,536

    public static final byte BLOCK_AIR = 0;
    public static final byte BLOCK_STONE = 1;
    public static final byte BLOCK_DIRT = 2;
    public static final byte BLOCK_GRASS = 3;
    public static final byte BLOCK_WATER = 4;

    private static final float SEA_LEVEL = 64.0f;
    private static final long CAVE_SEED_SALT = 0x9E37_79B9_7F4A_7C15L;

    private TerrainGenerator() {
    }

    /** Encodes `(seed, chunkX, chunkZ)` into the 16-byte little-endian input ABI. */
    public static byte[] encodeInput(long seed, int chunkX, int chunkZ) {
        byte[] buf = new byte[16];
        writeInput(seed, chunkX, chunkZ, buf);
        return buf;
    }

    public static void writeInput(long seed, int chunkX, int chunkZ, byte[] dst) {
        ByteBuffer.wrap(dst).order(ByteOrder.LITTLE_ENDIAN)
                .putLong(0, seed)
                .putInt(8, chunkX)
                .putInt(12, chunkZ);
    }

    public static void writeInput(long seed, int chunkX, int chunkZ, ByteBuffer dst) {
        dst.clear();
        dst.order(ByteOrder.LITTLE_ENDIAN);
        dst.putLong(seed);
        dst.putInt(chunkX);
        dst.putInt(chunkZ);
        dst.flip();
    }

    /**
     * Realistic, idiomatic Minecraft-mod style Java baseline: uses immutable
     * coordinate records ({@link SamplePos}) and allocates a fresh output array.
     */
    public static byte[] generateIdiomatic(long seed, int chunkX, int chunkZ) {
        byte[] out = new byte[CHUNK_VOLUME];
        long caveSeed = seed ^ CAVE_SEED_SALT;
        int baseWx = chunkX * CHUNK_X;
        int baseWz = chunkZ * CHUNK_Z;

        for (int z = 0; z < CHUNK_Z; z++) {
            for (int x = 0; x < CHUNK_X; x++) {
                int solidDepth = 0;
                for (int y = CHUNK_Y - 1; y >= 0; y--) {
                    SamplePos pos = new SamplePos(baseWx + x, y, baseWz + z);
                    float terrain = fbm3d(pos.scale(0.025f), 4, seed);
                    float baseDensity = (SEA_LEVEL - pos.y()) * 0.05f + terrain * 1.4f;

                    boolean isSolid;
                    if (y == 0) {
                        isSolid = true;
                    } else if (baseDensity > 0.0f) {
                        if (y > 4) {
                            float cave = fbm3d(pos.scale(0.06f), 2, caveSeed);
                            isSolid = cave <= 0.35f;
                        } else {
                            isSolid = true;
                        }
                    } else {
                        isSolid = false;
                    }

                    byte block;
                    if (isSolid) {
                        if (solidDepth == 0 && y >= 64) {
                            block = BLOCK_GRASS;
                        } else if (solidDepth < 4) {
                            block = BLOCK_DIRT;
                        } else {
                            block = BLOCK_STONE;
                        }
                        solidDepth++;
                    } else {
                        solidDepth = 0;
                        block = y < 64 ? BLOCK_WATER : BLOCK_AIR;
                    }

                    out[(y * CHUNK_Z + z) * CHUNK_X + x] = block;
                }
            }
        }
        return out;
    }

    /**
     * Best-case pure Java baseline: zero heap allocations inside loops, primitive
     * math only, writes into a caller-supplied reusable {@code byte[65536]}.
     */
    public static void generateOptimized(long seed, int chunkX, int chunkZ, byte[] out) {
        long caveSeed = seed ^ CAVE_SEED_SALT;
        int baseWx = chunkX * CHUNK_X;
        int baseWz = chunkZ * CHUNK_Z;

        for (int z = 0; z < CHUNK_Z; z++) {
            float wz = (float) (baseWz + z);
            for (int x = 0; x < CHUNK_X; x++) {
                float wx = (float) (baseWx + x);
                int solidDepth = 0;

                for (int y = CHUNK_Y - 1; y >= 0; y--) {
                    float wy = (float) y;
                    float terrain = fbm3d(wx * 0.025f, wy * 0.025f, wz * 0.025f, 4, seed);
                    float baseDensity = (SEA_LEVEL - wy) * 0.05f + terrain * 1.4f;

                    boolean isSolid;
                    if (y == 0) {
                        isSolid = true;
                    } else if (baseDensity > 0.0f) {
                        if (y > 4) {
                            float cave = fbm3d(wx * 0.06f, wy * 0.06f, wz * 0.06f, 2, caveSeed);
                            isSolid = cave <= 0.35f;
                        } else {
                            isSolid = true;
                        }
                    } else {
                        isSolid = false;
                    }

                    byte block;
                    if (isSolid) {
                        if (solidDepth == 0 && y >= 64) {
                            block = BLOCK_GRASS;
                        } else if (solidDepth < 4) {
                            block = BLOCK_DIRT;
                        } else {
                            block = BLOCK_STONE;
                        }
                        solidDepth++;
                    } else {
                        solidDepth = 0;
                        block = y < 64 ? BLOCK_WATER : BLOCK_AIR;
                    }

                    out[(y * CHUNK_Z + z) * CHUNK_X + x] = block;
                }
            }
        }
    }

    private record SamplePos(float x, float y, float z) {
        SamplePos scale(float factor) {
            return new SamplePos(x * factor, y * factor, z * factor);
        }
    }

    private static float fbm3d(SamplePos p, int octaves, long seed) {
        return fbm3d(p.x(), p.y(), p.z(), octaves, seed);
    }

    private static float fbm3d(float x, float y, float z, int octaves, long seed) {
        float sum = 0.0f;
        float amp = 0.5f;
        float freq = 1.0f;
        long octSeed = seed;
        for (int i = 0; i < octaves; i++) {
            sum += noise3d(x * freq, y * freq, z * freq, octSeed) * amp;
            freq *= 2.0f;
            amp *= 0.5f;
            octSeed += 0x9E37_79B9_7F4A_7C15L;
        }
        return sum;
    }

    private static float noise3d(float x, float y, float z, long seed) {
        int xi = fastFloor(x);
        int yi = fastFloor(y);
        int zi = fastFloor(z);

        float xf = x - (float) xi;
        float yf = y - (float) yi;
        float zf = z - (float) zi;

        float u = fade(xf);
        float v = fade(yf);
        float w = fade(zf);

        float n000 = grad3(hash3(xi, yi, zi, seed), xf, yf, zf);
        float n100 = grad3(hash3(xi + 1, yi, zi, seed), xf - 1.0f, yf, zf);
        float n010 = grad3(hash3(xi, yi + 1, zi, seed), xf, yf - 1.0f, zf);
        float n110 = grad3(hash3(xi + 1, yi + 1, zi, seed), xf - 1.0f, yf - 1.0f, zf);
        float n001 = grad3(hash3(xi, yi, zi + 1, seed), xf, yf, zf - 1.0f);
        float n101 = grad3(hash3(xi + 1, yi, zi + 1, seed), xf - 1.0f, yf, zf - 1.0f);
        float n011 = grad3(hash3(xi, yi + 1, zi + 1, seed), xf, yf - 1.0f, zf - 1.0f);
        float n111 = grad3(hash3(xi + 1, yi + 1, zi + 1, seed), xf - 1.0f, yf - 1.0f, zf - 1.0f);

        float x00 = lerp(n000, n100, u);
        float x10 = lerp(n010, n110, u);
        float x01 = lerp(n001, n101, u);
        float x11 = lerp(n011, n111, u);

        float y0 = lerp(x00, x10, v);
        float y1 = lerp(x01, x11, v);

        return lerp(y0, y1, w);
    }

    private static int fastFloor(float x) {
        int xi = (int) x;
        return ((float) xi) > x ? xi - 1 : xi;
    }

    private static float fade(float t) {
        return t * t * t * (t * (t * 6.0f - 15.0f) + 10.0f);
    }

    private static float lerp(float a, float b, float t) {
        return a + t * (b - a);
    }

    private static int hash3(int x, int y, int z, long seed) {
        long h = seed;
        h ^= ((long) x) * 0xBF58_476D_1CE4_E5B9L;
        h ^= ((long) y) * 0x94D0_49BB_1331_11EBL;
        h ^= ((long) z) * 0x517C_C1B7_2722_0A95L;
        h ^= h >>> 30;
        h *= 0xBF58_476D_1CE4_E5B9L;
        h ^= h >>> 27;
        h *= 0x94D0_49BB_1331_11EBL;
        h ^= h >>> 31;
        return (int) (h & 15L);
    }

    private static float grad3(int hash, float dx, float dy, float dz) {
        return switch (hash) {
            case 0, 12 -> dx + dy;
            case 1, 13 -> -dx + dy;
            case 2 -> dx - dy;
            case 3 -> -dx - dy;
            case 4 -> dx + dz;
            case 5 -> -dx + dz;
            case 6 -> dx - dz;
            case 7 -> -dx - dz;
            case 8 -> dy + dz;
            case 9, 14 -> -dy + dz;
            case 10 -> dy - dz;
            default -> -dy - dz;
        };
    }
}
