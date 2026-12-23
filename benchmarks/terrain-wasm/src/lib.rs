//! Deterministic 3D multi-octave terrain + cave density generator for a full
//! `16 x 256 x 16` chunk (65,536 voxels), matching `TerrainGenerator` in Java bit-for-bit.

pub const CHUNK_X: usize = 16;
pub const CHUNK_Y: usize = 256;
pub const CHUNK_Z: usize = 16;
pub const CHUNK_VOLUME: usize = CHUNK_X * CHUNK_Y * CHUNK_Z; // 65,536

pub const BLOCK_AIR: u8 = 0;
pub const BLOCK_STONE: u8 = 1;
pub const BLOCK_DIRT: u8 = 2;
pub const BLOCK_GRASS: u8 = 3;
pub const BLOCK_WATER: u8 = 4;

const SEA_LEVEL: f32 = 64.0;
const CAVE_SEED_SALT: u64 = 0x9E37_79B9_7F4A_7C15;

wasmcore_guest::export_allocator!();

wasmcore_guest::export_bytes!(generate_chunk => |input: &[u8]| {
    if input.len() < 16 {
        return Vec::new();
    }
    let seed = i64::from_le_bytes(input[0..8].try_into().unwrap()) as u64;
    let chunk_x = i32::from_le_bytes(input[8..12].try_into().unwrap());
    let chunk_z = i32::from_le_bytes(input[12..16].try_into().unwrap());

    let mut out = vec![0u8; CHUNK_VOLUME];
    generate_chunk_into(seed, chunk_x, chunk_z, &mut out);
    out
});

#[inline(always)]
fn fast_floor(x: f32) -> i32 {
    let xi = x as i32;
    if (xi as f32) > x { xi - 1 } else { xi }
}

#[inline(always)]
fn fade(t: f32) -> f32 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

#[inline(always)]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + t * (b - a)
}

#[inline(always)]
fn hash3(x: i32, y: i32, z: i32, seed: u64) -> i32 {
    let mut h = seed;
    h ^= (x as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= (y as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= (z as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
    h ^= h >> 30;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    (h & 15) as i32
}

#[inline(always)]
fn grad3(hash: i32, dx: f32, dy: f32, dz: f32) -> f32 {
    match hash {
        0 | 12 => dx + dy,
        1 | 13 => -dx + dy,
        2 => dx - dy,
        3 => -dx - dy,
        4 => dx + dz,
        5 => -dx + dz,
        6 => dx - dz,
        7 => -dx - dz,
        8 => dy + dz,
        9 | 14 => -dy + dz,
        10 => dy - dz,
        _ => -dy - dz,
    }
}

#[inline]
fn noise3d(x: f32, y: f32, z: f32, seed: u64) -> f32 {
    let xi = fast_floor(x);
    let yi = fast_floor(y);
    let zi = fast_floor(z);

    let xf = x - xi as f32;
    let yf = y - yi as f32;
    let zf = z - zi as f32;

    let u = fade(xf);
    let v = fade(yf);
    let w = fade(zf);

    let n000 = grad3(hash3(xi, yi, zi, seed), xf, yf, zf);
    let n100 = grad3(hash3(xi + 1, yi, zi, seed), xf - 1.0, yf, zf);
    let n010 = grad3(hash3(xi, yi + 1, zi, seed), xf, yf - 1.0, zf);
    let n110 = grad3(hash3(xi + 1, yi + 1, zi, seed), xf - 1.0, yf - 1.0, zf);
    let n001 = grad3(hash3(xi, yi, zi + 1, seed), xf, yf, zf - 1.0);
    let n101 = grad3(hash3(xi + 1, yi, zi + 1, seed), xf - 1.0, yf, zf - 1.0);
    let n011 = grad3(hash3(xi, yi + 1, zi + 1, seed), xf, yf - 1.0, zf - 1.0);
    let n111 = grad3(hash3(xi + 1, yi + 1, zi + 1, seed), xf - 1.0, yf - 1.0, zf - 1.0);

    let x00 = lerp(n000, n100, u);
    let x10 = lerp(n010, n110, u);
    let x01 = lerp(n001, n101, u);
    let x11 = lerp(n011, n111, u);

    let y0 = lerp(x00, x10, v);
    let y1 = lerp(x01, x11, v);

    lerp(y0, y1, w)
}

#[inline]
fn fbm3d(x: f32, y: f32, z: f32, octaves: usize, seed: u64) -> f32 {
    let mut sum = 0.0f32;
    let mut amp = 0.5f32;
    let mut freq = 1.0f32;
    let mut oct_seed = seed;
    for _ in 0..octaves {
        sum += noise3d(x * freq, y * freq, z * freq, oct_seed) * amp;
        freq *= 2.0;
        amp *= 0.5;
        oct_seed = oct_seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    }
    sum
}

pub fn generate_chunk_into(seed: u64, chunk_x: i32, chunk_z: i32, out: &mut [u8]) {
    let cave_seed = seed ^ CAVE_SEED_SALT;
    let base_wx = chunk_x.wrapping_mul(CHUNK_X as i32);
    let base_wz = chunk_z.wrapping_mul(CHUNK_Z as i32);

    for z in 0..CHUNK_Z {
        let wz = (base_wz + z as i32) as f32;
        for x in 0..CHUNK_X {
            let wx = (base_wx + x as i32) as f32;
            let mut solid_depth: i32 = 0;

            for y in (0..CHUNK_Y).rev() {
                let wy = y as f32;
                let terrain = fbm3d(wx * 0.025, wy * 0.025, wz * 0.025, 4, seed);
                let base_density = (SEA_LEVEL - wy) * 0.05 + terrain * 1.4;

                let is_solid = if y == 0 {
                    true
                } else if base_density > 0.0 {
                    if y > 4 {
                        let cave = fbm3d(wx * 0.06, wy * 0.06, wz * 0.06, 2, cave_seed);
                        cave <= 0.35
                    } else {
                        true
                    }
                } else {
                    false
                };

                let block = if is_solid {
                    let b = if solid_depth == 0 && y >= 64 {
                        BLOCK_GRASS
                    } else if solid_depth < 4 {
                        BLOCK_DIRT
                    } else {
                        BLOCK_STONE
                    };
                    solid_depth += 1;
                    b
                } else {
                    solid_depth = 0;
                    if y < 64 {
                        BLOCK_WATER
                    } else {
                        BLOCK_AIR
                    }
                };

                out[(y * CHUNK_Z + z) * CHUNK_X + x] = block;
            }
        }
    }
}
