//! Deterministic 3D voxel A* pathfinding benchmark for WasmCore.
//!
//! Input (28 bytes, little-endian):
//!   grid_w (i32), grid_h (i32), grid_d (i32), seed (i32),
//!   sx (i32), sy (i32), sz (i32) — actually let's pass:
//!   [0..4]   seed (u32)
//!   [4..8]   sx (i32)
//!   [8..12]  sy (i32)
//!   [12..16] sz (i32)
//!   [16..20] gx (i32)
//!   [20..24] gy (i32)
//!   [24..28] gz (i32)
//!   [28..32] runs (i32) — number of consecutive mazes solved per call
//!
//! Grid size is fixed at 32 x 16 x 32 (16,384 voxels) so both Java and Rust/WASM
//! use identical flat indexing and deterministic obstacle generation.
//!
//! Output (16 bytes, little-endian):
//!   [0..8]   sum of path lengths across all runs (i64, -1 added if unreachable)
//!   [8..16]  sum of expanded nodes across all runs (i64)

use core::cell::RefCell;

const W: usize = 32;
const H: usize = 16;
const D: usize = 32;
const TOTAL: usize = W * H * D;

const DIRS: [(i32, i32, i32); 6] = [
    (1, 0, 0),
    (-1, 0, 0),
    (0, 1, 0),
    (0, -1, 0),
    (0, 0, 1),
    (0, 0, -1),
];

struct Scratch {
    solid: Vec<u8>,
    g_score: Vec<u32>,
    seen_stamp: Vec<u32>,
    closed_stamp: Vec<u32>,
    heap_idx: Vec<u32>,
    heap_f: Vec<u32>,
    stamp: u32,
}

impl Scratch {
    fn new() -> Self {
        Self {
            solid: vec![0u8; TOTAL],
            g_score: vec![u32::MAX; TOTAL],
            seen_stamp: vec![0u32; TOTAL],
            closed_stamp: vec![0u32; TOTAL],
            heap_idx: Vec::with_capacity(4096),
            heap_f: Vec::with_capacity(4096),
            stamp: 1,
        }
    }

    #[inline]
    fn next_stamp(&mut self) -> u32 {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.seen_stamp.fill(0);
            self.closed_stamp.fill(0);
            self.stamp = 1;
        }
        self.stamp
    }

    #[inline]
    fn heap_push(&mut self, idx: u32, f: u32) {
        let mut pos = self.heap_idx.len();
        self.heap_idx.push(idx);
        self.heap_f.push(f);
        while pos > 0 {
            let parent = (pos - 1) >> 1;
            let pf = self.heap_f[parent];
            let pidx = self.heap_idx[parent];
            if f < pf || (f == pf && idx < pidx) {
                self.heap_f[pos] = pf;
                self.heap_idx[pos] = pidx;
                pos = parent;
            } else {
                break;
            }
        }
        self.heap_f[pos] = f;
        self.heap_idx[pos] = idx;
    }

    #[inline]
    fn heap_pop(&mut self) -> Option<(u32, u32)> {
        let len = self.heap_idx.len();
        if len == 0 {
            return None;
        }
        let top_idx = self.heap_idx[0];
        let top_f = self.heap_f[0];
        let last = len - 1;
        let last_idx = self.heap_idx.pop().unwrap();
        let last_f = self.heap_f.pop().unwrap();
        if last > 0 {
            let mut pos = 0;
            loop {
                let left = (pos << 1) + 1;
                if left >= last {
                    break;
                }
                let right = left + 1;
                let mut best = left;
                let mut bf = self.heap_f[left];
                let mut bidx = self.heap_idx[left];
                if right < last {
                    let rf = self.heap_f[right];
                    let ridx = self.heap_idx[right];
                    if rf < bf || (rf == bf && ridx < bidx) {
                        best = right;
                        bf = rf;
                        bidx = ridx;
                    }
                }
                if bf < last_f || (bf == last_f && bidx < last_idx) {
                    self.heap_f[pos] = bf;
                    self.heap_idx[pos] = bidx;
                    pos = best;
                } else {
                    break;
                }
            }
            self.heap_f[pos] = last_f;
            self.heap_idx[pos] = last_idx;
        }
        Some((top_idx, top_f))
    }
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::new());
}

#[inline]
fn cell_index(x: usize, y: usize, z: usize) -> usize {
    (y * D + z) * W + x
}

#[inline]
fn mix32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

fn generate_maze(solid: &mut [u8], seed: u32, sx: i32, sy: i32, sz: i32, gx: i32, gy: i32, gz: i32) {
    for y in 0..H {
        for z in 0..D {
            for x in 0..W {
                let mut h = seed
                    .wrapping_add((x as u32).wrapping_mul(374_761_393))
                    .wrapping_add((y as u32).wrapping_mul(668_265_263))
                    .wrapping_add((z as u32).wrapping_mul(2_147_483_647));
                h = mix32(h);

                // Layered baffle walls + scattered pillars create long, branch-heavy detours.
                let wall_x = (x == 8 && z < 26) || (x == 16 && z > 5) || (x == 24 && z < 26);
                let ceiling_gap = (y % 4 == 0) && ((x + z) % 7 != 0);
                let random_rock = (h & 31) < 11;
                solid[cell_index(x, y, z)] = if (wall_x && ceiling_gap) || random_rock {
                    1
                } else {
                    0
                };
            }
        }
    }
    // Keep start and goal cells (and their immediate neighbors) open.
    for &(cx, cy, cz) in &[(sx, sy, sz), (gx, gy, gz)] {
        if cx >= 0 && cx < W as i32 && cy >= 0 && cy < H as i32 && cz >= 0 && cz < D as i32 {
            solid[cell_index(cx as usize, cy as usize, cz as usize)] = 0;
        }
    }
}

#[inline]
fn manhattan(x: i32, y: i32, z: i32, gx: i32, gy: i32, gz: i32) -> u32 {
    x.abs_diff(gx) + y.abs_diff(gy) + z.abs_diff(gz)
}

fn solve_one(scratch: &mut Scratch, seed: u32, sx: i32, sy: i32, sz: i32, gx: i32, gy: i32, gz: i32) -> (i64, i64) {
    generate_maze(&mut scratch.solid, seed, sx, sy, sz, gx, gy, gz);
    let stamp = scratch.next_stamp();
    scratch.heap_idx.clear();
    scratch.heap_f.clear();

    let start_idx = cell_index(sx as usize, sy as usize, sz as usize) as u32;
    let goal_idx = cell_index(gx as usize, gy as usize, gz as usize) as u32;

    scratch.seen_stamp[start_idx as usize] = stamp;
    scratch.g_score[start_idx as usize] = 0;
    scratch.heap_push(start_idx, manhattan(sx, sy, sz, gx, gy, gz));

    let mut expanded: i64 = 0;
    while let Some((cur_idx, _)) = scratch.heap_pop() {
        let cu = cur_idx as usize;
        if scratch.closed_stamp[cu] == stamp {
            continue;
        }
        scratch.closed_stamp[cu] = stamp;
        expanded += 1;

        if cur_idx == goal_idx {
            return (scratch.g_score[cu] as i64, expanded);
        }

        let x = (cu % W) as i32;
        let rem = cu / W;
        let z = (rem % D) as i32;
        let y = (rem / D) as i32;
        let cur_g = scratch.g_score[cu];

        for &(dx, dy, dz) in &DIRS {
            let nx = x + dx;
            let ny = y + dy;
            let nz = z + dz;
            if nx < 0 || nx >= W as i32 || ny < 0 || ny >= H as i32 || nz < 0 || nz >= D as i32 {
                continue;
            }
            let nu = cell_index(nx as usize, ny as usize, nz as usize);
            if scratch.solid[nu] != 0 || scratch.closed_stamp[nu] == stamp {
                continue;
            }
            let tentative_g = cur_g + 1;
            if scratch.seen_stamp[nu] != stamp || tentative_g < scratch.g_score[nu] {
                scratch.seen_stamp[nu] = stamp;
                scratch.g_score[nu] = tentative_g;
                let f = tentative_g + manhattan(nx, ny, nz, gx, gy, gz);
                scratch.heap_push(nu as u32, f);
            }
        }
    }

    (-1, expanded)
}

#[inline]
fn read_u32_le(input: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        input[offset],
        input[offset + 1],
        input[offset + 2],
        input[offset + 3],
    ])
}

wasmcore_guest::export_allocator!();

wasmcore_guest::export_bytes!(solve_astar_batch => |input: &[u8]| {
    if input.len() < 32 {
        return vec![0u8; 16];
    }
    let seed = read_u32_le(input, 0);
    let sx = read_u32_le(input, 4) as i32;
    let sy = read_u32_le(input, 8) as i32;
    let sz = read_u32_le(input, 12) as i32;
    let gx = read_u32_le(input, 16) as i32;
    let gy = read_u32_le(input, 20) as i32;
    let gz = read_u32_le(input, 24) as i32;
    let runs = read_u32_le(input, 28) as i32;

    let mut total_cost: i64 = 0;
    let mut total_expanded: i64 = 0;

    SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        for i in 0..runs {
            let (cost, expanded) = solve_one(
                &mut scratch,
                seed.wrapping_add((i as u32).wrapping_mul(1013)),
                sx, sy, sz,
                gx, gy, gz,
            );
            total_cost += cost;
            total_expanded += expanded;
        }
    });

    let mut out = vec![0u8; 16];
    out[0..8].copy_from_slice(&total_cost.to_le_bytes());
    out[8..16].copy_from_slice(&total_expanded.to_le_bytes());
    out
});
