use rayon::prelude::*;
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};

#[cfg(target_os = "macos")]
mod metal;

#[cfg(target_arch = "aarch64")]
mod springs;

#[cfg(target_arch = "x86_64")]
mod x86;

#[cfg(target_arch = "x86_64")]
use x86::repel_batches;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Point {
    x: f32,
    y: f32,
}

#[derive(Deserialize)]
pub(crate) struct Field {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

#[derive(Deserialize)]
struct Node {
    group: String,
}

#[derive(Deserialize)]
struct Edge {
    source: usize,
    target: usize,
}

impl Field {
    pub(crate) fn is_valid(&self) -> bool {
        self.nodes.len() <= u32::MAX as usize / 48
            && self.edges.len() <= u32::MAX as usize / 2
            && self
                .edges
                .iter()
                .all(|edge| edge.source < self.nodes.len() && edge.target < self.nodes.len())
    }

    pub(crate) fn positions(&self) -> (&'static str, Vec<u8>) {
        if self.nodes.is_empty() {
            return ("CPU", Vec::new());
        }
        #[cfg(target_os = "macos")]
        match metal::layout_metal(self) {
            Ok(points) => return ("Metal", encode(points)),
            Err(error) => eprintln!("[build-graph] Metal layout unavailable: {error}"),
        }
        ("CPU", encode(layout_cpu(self)))
    }
}

fn encode(points: Vec<Point>) -> Vec<u8> {
    let mut data = Vec::with_capacity(points.len() * 8);
    for point in points {
        data.extend_from_slice(&point.x.to_le_bytes());
        data.extend_from_slice(&point.y.to_le_bytes());
    }
    data
}

const LEVELS: usize = 13;
const SPACE: f32 = (1 << LEVELS) as f32;
const ALPHA_MIN: f64 = 0.001;
const FRICTION: f32 = 0.9;
const TILE_SIDE: usize = 8;
const TILE_AREA: usize = TILE_SIDE * TILE_SIDE;
const NODES_PER_TASK: usize = 1024;
const CACHED_WINDOW_MAX_SIDE: usize = 512;

// Cosmos v1's grid many-body solver with the Field viewer's configuration.
// Each force updates positions separately, in the same order as the WebGL passes.
struct PreparedLayout {
    points: Vec<Point>,
    mass_order: Vec<usize>,
    jitter: Vec<Point>,
    links: [Vec<Vec<Link>>; 2],
    repulsion: f32,
}

fn prepare(field: &Field, points: Vec<Point>) -> PreparedLayout {
    let mut degree = vec![0usize; points.len()];
    for edge in &field.edges {
        degree[edge.source] += 1;
        degree[edge.target] += 1;
    }
    // Cosmos accumulates the mass textures in stable ascending degree order.
    let mut order: Vec<_> = (0..points.len()).collect();
    order.sort_by_key(|&i| degree[i]);

    let mut random = 42u32;
    let mut next = || {
        // A fixed stream for reproducible native runs and WebGL comparisons.
        random = random.wrapping_mul(1664525).wrapping_add(1013904223);
        f64::from(random) / 4294967296.0
    };
    let mut jitter = vec![Point::default(); points.len()];
    let side = (points.len() as f64).sqrt().ceil() as usize;
    // The WebGL mass shader samples texel boundaries via index / texture size.
    // This reproduces the Float32 reciprocal and nearest sampling on the
    // comparison backend, including rounding for non-power-of-two textures.
    let reciprocal = 1.0 / side as f32;
    let texture_axis: Vec<_> = (0..side)
        .map(|i| (i as f32 * reciprocal * side as f32) as usize)
        .collect();
    let mass_order: Vec<_> = (0..points.len())
        .map(|i| order[texture_axis[i / side] * side + texture_axis[i % side]])
        .collect();
    for sorted in 0..side * side {
        let x = ((next() * 2.0 - 1.0) * 1e-5) as f32;
        let y = ((next() * 2.0 - 1.0) * 1e-5) as f32;
        if let Some(&i) = order.get(sorted) {
            jitter[i] = Point { x, y };
        }
    }
    let links = [
        links(field, &degree, false, &mut next),
        links(field, &degree, true, &mut next),
    ];
    let repulsion =
        (1.3 - 0.6 * ((points.len() as f64 - 15000.0) / 105000.0).clamp(0.0, 1.0)) as f32;
    PreparedLayout {
        points,
        mass_order,
        jitter,
        links,
        repulsion,
    }
}

fn decay() -> f64 {
    1.0 - ALPHA_MIN.powf(1.0 / 1000.0)
}

fn layout_cpu(field: &Field) -> Vec<Point> {
    let prepared = prepare(field, field_seed(field));
    let PreparedLayout {
        mut points,
        mass_order,
        jitter,
        links,
        repulsion,
    } = prepared;
    // Gravity puts every point strictly inside the space. At theta = 1
    // the 2×2 level then has no cells outside the neighborhood.
    let mut levels: Vec<_> = (2..=LEVELS).map(Grid::new).collect();
    let mut output = points.clone();
    let mut samples = vec![Sample::default(); mass_order.len()];
    let decay = decay();
    let mut alpha = 1.0;
    let springs = Springs::new(links);
    let parallel_grids = points.len() >= NODES_PER_TASK;
    while alpha >= ALPHA_MIN {
        let a = alpha as f32;
        for point in &mut points {
            let gravity = 0.6 * a * 0.1;
            advance(
                point,
                Point {
                    x: (SPACE / 2.0 - point.x) * gravity,
                    y: (SPACE / 2.0 - point.y) * gravity,
                },
            );
        }
        for (sample, &i) in samples.iter_mut().zip(&mass_order) {
            let point = points[i];
            *sample = Sample {
                point,
                col: point.x as u16,
                row: point.y as u16,
            };
        }
        let strength = a * repulsion;
        let skip_coarsest = central_cells_only(&points);
        let active_grids = &mut levels[usize::from(skip_coarsest)..];
        if parallel_grids {
            active_grids
                .par_iter_mut()
                .for_each(|level| level.rebuild(&samples, strength));
        } else {
            for level in &mut *active_grids {
                level.rebuild(&samples, strength);
            }
        }
        output
            .par_iter_mut()
            .zip(&points)
            .zip(&jitter)
            .with_min_len(NODES_PER_TASK)
            .for_each(|((destination, &point), &noise)| {
                *destination = point;
                let regular = if skip_coarsest {
                    push_regular(point, noise, strength, active_grids)
                } else {
                    None
                };
                let force = regular.unwrap_or_else(|| {
                    let window = if skip_coarsest {
                        ForceWindow::FIRST.inner(point, SPACE / 4.0).subdivide()
                    } else {
                        ForceWindow::FIRST
                    };
                    push_from(
                        point,
                        noise,
                        strength,
                        active_grids,
                        window,
                        Point::default(),
                    )
                });
                advance(destination, force);
            });
        std::mem::swap(&mut points, &mut output);
        if let Some(springs) = &springs {
            let spring = 1.7 * a;
            for pass in 0..2 {
                springs.apply(pass, &points, &mut output, spring);
                std::mem::swap(&mut points, &mut output);
            }
        }
        alpha += -alpha * decay;
    }
    // Cosmos presents the framebuffer from before the final force update.
    output
}

enum Springs {
    Scalar([Vec<Vec<Link>>; 2]),
    #[cfg(target_arch = "aarch64")]
    Batched([springs::Plan; 2]),
}

impl Springs {
    fn new(links: [Vec<Vec<Link>>; 2]) -> Option<Self> {
        if links[0].iter().all(Vec::is_empty) {
            return None;
        }
        #[cfg(target_arch = "aarch64")]
        if links[0].len() >= NODES_PER_TASK && u32::try_from(links[0].len()).is_ok() {
            return Some(Self::Batched(links.map(springs::Plan::new)));
        }
        Some(Self::Scalar(links))
    }

    fn apply(&self, pass: usize, points: &[Point], output: &mut [Point], spring: f32) {
        match self {
            Self::Scalar(rows) => output
                .par_iter_mut()
                .zip(points)
                .zip(&rows[pass])
                .with_min_len(NODES_PER_TASK)
                .for_each(|((result, &point), row)| {
                    *result = spring_point(point, row, points, spring);
                }),
            #[cfg(target_arch = "aarch64")]
            Self::Batched(plans) => plans[pass].apply(points, output, spring),
        }
    }
}

fn central_cells_only(points: &[Point]) -> bool {
    // At the 4x4 grid, every point strictly inside these bounds visits the
    // central two cells on each axis only through the subsequent levels.
    // The half-unit margin keeps the inner bounds clear of Float32 rounding
    // at the cell edges, where the outer band can include a central cell.
    const LOW: f32 = SPACE / 4.0 + 0.5;
    const HIGH: f32 = SPACE * 0.75 - 0.5;
    points
        .iter()
        .all(|p| p.x >= LOW && p.x <= HIGH && p.y >= LOW && p.y <= HIGH)
}

#[inline]
fn spring_point(mut point: Point, row: &[Link], points: &[Point], spring: f32) -> Point {
    let mut velocity = Point::default();
    for link in row {
        let other = points[link.target];
        let dx = other.x - (point.x + velocity.x);
        let dy = other.y - (point.y + velocity.y);
        let distance = (dx * dx + dy * dy).sqrt().max(link.rest * 0.99);
        let force = ((distance - link.rest) / distance) * spring * link.strength * link.bias;
        velocity.x += dx * force;
        velocity.y += dy * force;
    }
    advance(&mut point, velocity);
    point
}

fn advance(point: &mut Point, force: Point) {
    point.x = (point.x + FRICTION * force.x).clamp(0.0, SPACE);
    point.y = (point.y + FRICTION * force.y).clamp(0.0, SPACE);
}

fn field_seed(field: &Field) -> Vec<Point> {
    let count = field.nodes.len();
    let mut groups = BTreeMap::<&str, (usize, usize, [f64; 2])>::new();
    for node in &field.nodes {
        groups.entry(&node.group).or_default().0 += 1;
    }
    let angle = 2.399963229728653;
    let spread = ((count as f64).sqrt() * 11.0).max(80.0);
    let group_count = groups.len();
    for (i, (_, _, anchor)) in groups.values_mut().enumerate() {
        let r = if group_count > 1 {
            spread * ((i as f64 + 0.5) / group_count as f64).sqrt()
        } else {
            0.0
        };
        let a = i as f64 * angle;
        *anchor = [r * a.cos(), r * a.sin()];
    }
    let mut minimum = [f64::INFINITY; 2];
    let mut maximum = [f64::NEG_INFINITY; 2];
    let seed: Vec<_> = field
        .nodes
        .iter()
        .map(|node| {
            let (size, ordinal, anchor) = groups.get_mut(node.group.as_str()).unwrap();
            *ordinal += 1;
            let a = *ordinal as f64 * angle;
            let r =
                ((*size as f64).sqrt() * 5.0).max(14.0) * (*ordinal as f64 / *size as f64).sqrt();
            let p = [anchor[0] + r * a.cos(), anchor[1] + r * a.sin()];
            for d in 0..2 {
                minimum[d] = minimum[d].min(p[d]);
                maximum[d] = maximum[d].max(p[d]);
            }
            p
        })
        .collect();
    // Cosmos rescales the caller's seed to its square simulation space.
    let span = (maximum[0] - minimum[0]).max(maximum[1] - minimum[1]);
    let map = |p, d: usize| {
        let padding = (span - (maximum[d] - minimum[d])) / 2.0;
        let low = minimum[d] - padding;
        let high = maximum[d] + padding;
        if low == high {
            SPACE / 2.0
        } else {
            ((p - low) / (high - low) * f64::from(SPACE)) as f32
        }
    };
    seed.into_iter()
        .map(|[x, y]| Point {
            x: map(x, 0),
            y: map(y, 1),
        })
        .collect()
}

struct Link {
    target: usize,
    bias: f32,
    strength: f32,
    rest: f32,
}

fn links(
    field: &Field,
    degree: &[usize],
    reverse: bool,
    random: &mut impl FnMut() -> f64,
) -> Vec<Vec<Link>> {
    let mut rows: Vec<Vec<usize>> = vec![Vec::new(); field.nodes.len()];
    let mut insertion_order = Vec::new();
    let mut seen = HashSet::new();
    for edge in &field.edges {
        let (from, to) = if reverse {
            (edge.target, edge.source)
        } else {
            (edge.source, edge.target)
        };
        if seen.insert((from, to)) {
            if rows[from].is_empty() {
                insertion_order.push(from);
            }
            rows[from].push(to);
        }
    }
    let mut springs: Vec<Vec<Link>> = (0..rows.len()).map(|_| Vec::new()).collect();
    for from in insertion_order {
        springs[from] = rows[from]
            .iter()
            .map(|&target| {
                let draw = random() as f32;
                Link {
                    target,
                    bias: (degree[target] as f64 / (degree[from] + degree[target]) as f64) as f32,
                    strength: (1.0 / degree[from].min(degree[target]) as f64).sqrt() as f32,
                    rest: (draw * (1.2_f32 - 1.0) + 1.0) * 5.0,
                }
            })
            .collect();
    }
    springs
}

#[derive(Clone, Copy, Default)]
struct Sample {
    point: Point,
    col: u16,
    row: u16,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Mass {
    x: f32,
    y: f32,
    count: u32,
}

struct Grid {
    side: usize,
    tile_row: usize,
    cell: f32,
    shift: usize,
    tiles: Vec<u32>,
    used_tiles: Vec<usize>,
    used_cells: Vec<usize>,
    masses: Vec<Mass>,
    windows: Option<Neighborhoods>,
    occupancy: Vec<u64>,
}

impl Grid {
    fn new(level: usize) -> Self {
        let side = 1usize << level;
        let tile_row = side.div_ceil(TILE_SIDE);
        Self {
            side,
            tile_row,
            cell: SPACE / side as f32,
            shift: LEVELS - level,
            tiles: vec![0; tile_row * tile_row],
            used_tiles: Vec::new(),
            used_cells: Vec::new(),
            masses: vec![Mass::default(); TILE_AREA],
            windows: (8..=CACHED_WINDOW_MAX_SIDE)
                .contains(&side)
                .then(|| Neighborhoods::new(side)),
            occupancy: vec![0],
        }
    }

    fn slot(&self, col: usize, row: usize) -> (usize, usize) {
        let tile = (row / TILE_SIDE) * self.tile_row + col / TILE_SIDE;
        let slot = (row % TILE_SIDE) * TILE_SIDE + col % TILE_SIDE;
        (tile, slot)
    }

    fn rebuild(&mut self, samples: &[Sample], strength: f32) {
        for tile in self.used_tiles.drain(..) {
            self.tiles[tile] = 0;
        }
        if let Some(windows) = &mut self.windows {
            windows.clear(self.side);
        }
        self.used_cells.clear();
        let sparse = self.side >= CACHED_WINDOW_MAX_SIDE;
        if sparse {
            self.occupancy.truncate(1);
        } else {
            self.masses.truncate(TILE_AREA);
        }
        for sample in samples {
            let col = usize::from(sample.col >> self.shift);
            let row = usize::from(sample.row >> self.shift);
            // Coordinates right on the upper boundary are clipped by the GPU viewport.
            if row >= self.side || col >= self.side {
                continue;
            }
            let (tile, slot) = self.slot(col, row);
            if self.tiles[tile] == 0 {
                self.used_tiles.push(tile);
                // Fine grids reuse their arena across ticks. The occupancy bit
                // determines when a cell needs to be initialized this tick.
                let start = if sparse {
                    let start = self.occupancy.len() * TILE_AREA;
                    self.occupancy.push(0);
                    start
                } else {
                    self.masses.len()
                };
                if self.masses.len() < start + TILE_AREA {
                    self.masses.resize(start + TILE_AREA, Mass::default());
                }
                self.tiles[tile] = start as u32;
            }
            let index = self.tiles[tile] as usize + slot;
            let mass = &mut self.masses[index];
            if sparse {
                let occupancy = &mut self.occupancy[index / TILE_AREA];
                let bit = 1_u64 << slot;
                if *occupancy & bit == 0 {
                    *occupancy |= bit;
                    *mass = Mass::default();
                }
            }
            if mass.count == 0 {
                if let Some(windows) = &mut self.windows {
                    if (2..self.side - 2).contains(&col) && (2..self.side - 2).contains(&row) {
                        windows.occupied.push((col, row));
                    }
                }
            }
            // Remember the cell on its second sample. Singletons already
            // store their center and empty cells never need a division.
            if mass.count == 1 {
                self.used_cells.push(index);
            }
            mass.x += sample.point.x;
            mass.y += sample.point.y;
            mass.count += 1;
        }
        // Divide once per occupied cell while preserving the original
        // summation order and the same two Float32 divisions.
        for &i in &self.used_cells {
            let mass = &mut self.masses[i];
            mass.x /= mass.count as f32;
            mass.y /= mass.count as f32;
        }
        if let Some(mut windows) = self.windows.take() {
            windows.populate(self, strength);
            self.windows = Some(windows);
        }
    }

    fn occupied_window(&self, col: usize, row: usize) -> OccupiedWindow {
        let index = (row / TILE_SIDE) * self.tile_row + col / TILE_SIDE;
        let x = col % TILE_SIDE;
        let y = row % TILE_SIDE;
        let base = [
            self.tiles[index],
            if x > 2 { self.tiles[index + 1] } else { 0 },
            if y > 2 {
                self.tiles[index + self.tile_row]
            } else {
                0
            },
            if x > 2 && y > 2 {
                self.tiles[index + self.tile_row + 1]
            } else {
                0
            },
        ]
        .map(|offset| offset as usize);
        let mask = |i: usize| self.occupancy[base[i] / TILE_AREA];
        let aligned = |i| {
            let first = mask(i) >> (y * 8);
            if y > 2 {
                first | (mask(i + 2) << ((8 - y) * 8))
            } else {
                first
            }
        };
        let within_tile = 0x0101010101010101 * (0xff >> x);
        let right = if x > 2 {
            (aligned(1) << (8 - x)) & !within_tile
        } else {
            0
        };
        let cells = ((aligned(0) >> x) & within_tile) | right;
        OccupiedWindow { base, cells, x, y }
    }

    #[inline]
    fn at(&self, col: usize, row: usize) -> Mass {
        let (tile, slot) = self.slot(col, row);
        let start = self.tiles[tile] as usize;
        if self.side >= CACHED_WINDOW_MAX_SIDE
            && self.occupancy[start / TILE_AREA] & (1_u64 << slot) == 0
        {
            return Mass::default();
        }
        self.masses[start + slot]
    }

    #[inline(always)]
    fn repel(&self, col: usize, row: usize, point: Point, strength: f32) -> Point {
        repel(self.at(col, row), point, strength)
    }
}

struct OccupiedWindow {
    base: [usize; 4],
    cells: u64,
    x: usize,
    y: usize,
}

impl OccupiedWindow {
    fn ordered_visits(&self, key: usize) -> u32 {
        let (order, mask) = &INTERIOR_VISITS[key];
        let mut cells = self.cells & mask;
        let mut visits = 0u32;
        while cells != 0 {
            visits |= order[cells.trailing_zeros() as usize];
            cells &= cells - 1;
        }
        visits
    }

    fn offsets(&self, key: usize) -> &[u8; 27] {
        &INTERIOR_OFFSETS[self.y * TILE_SIDE + self.x][key]
    }

    // Only called for cells whose current occupancy bit is set.
    fn mass_at(&self, grid: &Grid, offset: u8) -> Mass {
        let offset = usize::from(offset);
        grid.masses[self.base[offset / TILE_AREA] + offset % TILE_AREA]
    }

    #[cfg(test)]
    fn at(&self, grid: &Grid, col: usize, row: usize) -> Mass {
        self.mass_at(grid, packed_offset(self.x + col, self.y + row))
    }
}

fn repel(m: Mass, point: Point, strength: f32) -> Point {
    if m.x <= 0.0 || m.y <= 0.0 || m.count == 0 {
        return Point::default();
    }
    repel_occupied(m, point, strength)
}

#[inline]
fn repel_occupied(m: Mass, point: Point, strength: f32) -> Point {
    let dx = point.x - m.x;
    let dy = point.y - m.y;
    let square = dx * dx + dy * dy;
    if square == 0.0 {
        return Point::default();
    }
    let distance = square.sqrt();
    let softened = if square < 1.0 {
        distance.sqrt()
    } else {
        distance
    };
    let scale = (strength * m.count as f32 / softened) / distance;
    Point {
        x: dx * scale,
        y: dy * scale,
    }
}

// Repulsion usually visits the 27 cells outside a 3×3 neighborhood in a
// 6×6 window. Store the four interior cases in shader accumulation order.
const INTERIOR_WINDOWS: [[(usize, usize); 27]; 4] = interior_windows();

// Convert the occupied cells into bits in shader accumulation order.
const INTERIOR_VISITS: [([u32; 64], u64); 4] = interior_visits();

// Each offset identifies a tile and a slot in its 8 by 8 mass array.
const INTERIOR_OFFSETS: [[[u8; 27]; 4]; TILE_AREA] = interior_offsets();

const fn packed_offset(col: usize, row: usize) -> u8 {
    let tile = (row / TILE_SIDE) * 2 + col / TILE_SIDE;
    let slot = (row % TILE_SIDE) * TILE_SIDE + col % TILE_SIDE;
    (tile * TILE_AREA + slot) as u8
}

const fn interior_offsets() -> [[[u8; 27]; 4]; TILE_AREA] {
    let mut offsets = [[[0; 27]; 4]; TILE_AREA];
    let mut origin = 0;
    while origin < TILE_AREA {
        let mut key = 0;
        while key < 4 {
            let mut i = 0;
            while i < 27 {
                let (col, row) = INTERIOR_WINDOWS[key][i];
                offsets[origin][key][i] =
                    packed_offset(origin % TILE_SIDE + col, origin / TILE_SIDE + row);
                i += 1;
            }
            key += 1;
        }
        origin += 1;
    }
    offsets
}

const fn interior_visits() -> [([u32; 64], u64); 4] {
    let mut windows = [([0; 64], 0); 4];
    let mut key = 0;
    while key < 4 {
        let mut index = 0;
        while index < 27 {
            let (col, row) = INTERIOR_WINDOWS[key][index];
            let bit = 8 * row + col;
            windows[key].0[bit] = 1 << index;
            windows[key].1 |= 1 << bit;
            index += 1;
        }
        key += 1;
    }
    windows
}

const fn interior_windows() -> [[(usize, usize); 27]; 4] {
    let mut windows = [[(0, 0); 27]; 4];
    let mut key = 0;
    while key < 4 {
        let left = 1 + key % 2;
        let top = 1 + key / 2;
        let right = left + 3;
        let bottom = top + 3;
        let mut index = 0;
        let mut i = 0;
        while i < 6 {
            let mut j = 0;
            while j < 2 {
                if j < left && top + i < 6 {
                    windows[key][index] = (j, top + i);
                    index += 1;
                }
                if i < right && j < top {
                    windows[key][index] = (i, j);
                    index += 1;
                }
                if right + j < 6 && i < bottom {
                    windows[key][index] = (right + j, i);
                    index += 1;
                }
                if left + i < 6 && bottom + j < 6 {
                    windows[key][index] = (left + i, bottom + j);
                    index += 1;
                }
                j += 1;
            }
            i += 1;
        }
        key += 1;
    }
    windows
}

// Neighboring nodes often read the same window at coarser scales. Pack its
// occupied cells in visit order once per tick, so empty cells require no work
// in the force loop.
#[derive(Default)]
struct MassBatch {
    x: [f32; 4],
    y: [f32; 4],
    weight: [f32; 4],
}

const BATCHES_PER_WINDOW: usize = 27usize.div_ceil(4);

struct Neighborhoods {
    occupied: Vec<(usize, usize)>,
    slots: Vec<u32>,
    counts: Vec<u8>,
    batches: Vec<MassBatch>,
}

impl Neighborhoods {
    fn new(side: usize) -> Self {
        Self {
            occupied: Vec::new(),
            slots: vec![0; side * side],
            counts: Vec::new(),
            batches: Vec::new(),
        }
    }

    fn clear(&mut self, side: usize) {
        for (col, row) in self.occupied.drain(..) {
            self.slots[row * side + col] = 0;
        }
    }

    fn populate(&mut self, grid: &Grid, strength: f32) {
        let count = self.occupied.len();
        let needed = count * BATCHES_PER_WINDOW;
        if needed > self.batches.len() {
            self.batches.resize_with(needed, MassBatch::default);
        }
        self.counts.resize(count, 0);
        for (index, &(col, row)) in self.occupied.iter().enumerate() {
            self.slots[row * grid.side + col] = (index + 1) as u32;
        }

        // Fixed slots let independent windows pack directly into disjoint
        // slices and remove the serial append step on the densest grid.
        let batches = &mut self.batches[..needed];
        if grid.side == CACHED_WINDOW_MAX_SIDE && count >= 512 {
            batches
                .par_chunks_mut(BATCHES_PER_WINDOW)
                .zip(&mut self.counts)
                .zip(&self.occupied)
                .with_min_len(128)
                .for_each(|((batches, count), &cell)| {
                    *count = pack_window(grid, cell, strength, batches)
                });
        } else {
            for ((batches, count), &cell) in batches
                .chunks_mut(BATCHES_PER_WINDOW)
                .zip(&mut self.counts)
                .zip(&self.occupied)
            {
                *count = pack_window(grid, cell, strength, batches);
            }
        }
    }

    fn get(&self, col: usize, row: usize, side: usize) -> Option<&[MassBatch]> {
        let index = self.slots[row * side + col].checked_sub(1)? as usize;
        let first = index * BATCHES_PER_WINDOW;
        Some(&self.batches[first..first + usize::from(self.counts[index])])
    }
}

#[inline]
fn pack_window(
    grid: &Grid,
    (col, row): (usize, usize),
    strength: f32,
    batches: &mut [MassBatch],
) -> u8 {
    let left = (col & !1) - 2;
    let top = (row & !1) - 2;
    let key = (col & 1) + 2 * (row & 1);
    let mut index = 0;
    let mut batch = MassBatch::default();
    let mut lane = 0;
    let mut add = |mass: Mass| {
        if mass.x > 0.0 && mass.y > 0.0 {
            batch.x[lane] = mass.x;
            batch.y[lane] = mass.y;
            batch.weight[lane] = strength * mass.count as f32;
            lane += 1;
            if lane == 4 {
                batches[index] = std::mem::take(&mut batch);
                index += 1;
                lane = 0;
            }
        }
    };
    let order = &INTERIOR_WINDOWS[key];
    if grid.side >= CACHED_WINDOW_MAX_SIDE {
        let window = grid.occupied_window(left, top);
        let offsets = window.offsets(key);
        let mut visits = window.ordered_visits(key);
        while visits != 0 {
            add(next_mass(grid, &window, offsets, &mut visits));
        }
    } else {
        for &(x, y) in order {
            add(grid.at(left + x, top + y));
        }
    }
    if lane != 0 {
        batches[index] = batch;
        index += 1;
    }
    index as u8
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn repel_batches(batches: &[MassBatch], point: Point) -> Point {
    use std::arch::aarch64::*;

    // NEON is available on the arm64 macOS target. The array loads
    // access four initialized Float32 values from each batch.
    unsafe {
        let px = vdupq_n_f32(point.x);
        let py = vdupq_n_f32(point.y);
        let mut sum = vdup_n_f32(0.0);
        for batch in batches {
            sum = accumulate_four(
                sum,
                vsubq_f32(px, vld1q_f32(batch.x.as_ptr())),
                vsubq_f32(py, vld1q_f32(batch.y.as_ptr())),
                vld1q_f32(batch.weight.as_ptr()),
            );
        }
        Point {
            x: vget_lane_f32::<0>(sum),
            y: vget_lane_f32::<1>(sum),
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
unsafe fn accumulate_four(
    mut sum: std::arch::aarch64::float32x2_t,
    x: std::arch::aarch64::float32x4_t,
    y: std::arch::aarch64::float32x4_t,
    weights: std::arch::aarch64::float32x4_t,
) -> std::arch::aarch64::float32x2_t {
    use std::arch::aarch64::*;

    unsafe {
        let square = vaddq_f32(vmulq_f32(x, x), vmulq_f32(y, y));
        let distance = vsqrtq_f32(square);
        let softened = if vminvq_f32(square) < 1.0 {
            vbslq_f32(
                vcltq_f32(square, vdupq_n_f32(1.0)),
                vsqrtq_f32(distance),
                distance,
            )
        } else {
            distance
        };
        let factor = vdivq_f32(vdivq_f32(weights, softened), distance);
        let positive = vcgtq_f32(square, vdupq_n_f32(0.0));
        let sum_x = vreinterpretq_f32_u32(vandq_u32(
            positive,
            vreinterpretq_u32_f32(vmulq_f32(x, factor)),
        ));
        let sum_y = vreinterpretq_f32_u32(vandq_u32(
            positive,
            vreinterpretq_u32_f32(vmulq_f32(y, factor)),
        ));
        let x_low = vget_low_f32(sum_x);
        let x_high = vget_high_f32(sum_x);
        let y_low = vget_low_f32(sum_y);
        let y_high = vget_high_f32(sum_y);
        // Keep the original order of Float32 additions for each point.
        sum = vadd_f32(sum, vzip1_f32(x_low, y_low));
        sum = vadd_f32(sum, vzip2_f32(x_low, y_low));
        sum = vadd_f32(sum, vzip1_f32(x_high, y_high));
        vadd_f32(sum, vzip2_f32(x_high, y_high))
    }
}

#[inline(always)]
fn next_mass(grid: &Grid, window: &OccupiedWindow, offsets: &[u8; 27], visits: &mut u32) -> Mass {
    let offset = offsets[visits.trailing_zeros() as usize];
    *visits &= *visits - 1;
    window.mass_at(grid, offset)
}

#[inline]
fn repel_sparse_window(
    grid: &Grid,
    window: &OccupiedWindow,
    offsets: &[u8; 27],
    mut visits: u32,
    point: Point,
    strength: f32,
) -> Point {
    let mut sum = Point::default();
    #[cfg(target_arch = "x86_64")]
    if visits.count_ones() >= 4 {
        sum = x86::repel_sparse_batches(grid, window, offsets, &mut visits, point, strength);
    }
    #[cfg(target_arch = "aarch64")]
    if visits.count_ones() >= 4 {
        use std::arch::aarch64::*;

        // Each Mass has three initialized 32-bit fields in C layout.
        // The structure load separates them into x, y and integer counts.
        unsafe {
            let px = vdupq_n_f32(point.x);
            let py = vdupq_n_f32(point.y);
            let strength = vdupq_n_f32(strength);
            let mut lanes = vdup_n_f32(0.0);
            for _ in 0..visits.count_ones() / 4 {
                let masses: [Mass; 4] =
                    std::array::from_fn(|_| next_mass(grid, window, offsets, &mut visits));
                let fields = vld3q_f32(masses.as_ptr().cast());
                let count = vcvtq_f32_u32(vreinterpretq_u32_f32(fields.2));
                lanes = accumulate_four(
                    lanes,
                    vsubq_f32(px, fields.0),
                    vsubq_f32(py, fields.1),
                    vmulq_f32(strength, count),
                );
            }
            sum.x = vget_lane_f32::<0>(lanes);
            sum.y = vget_lane_f32::<1>(lanes);
        }
    }
    while visits != 0 {
        let mass = next_mass(grid, window, offsets, &mut visits);
        let force = repel_occupied(mass, point, strength);
        sum.x += force.x;
        sum.y += force.y;
    }
    sum
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
fn repel_batches(batches: &[MassBatch], point: Point) -> Point {
    let mut sum = Point::default();
    for batch in batches {
        for i in 0..4 {
            let (dx, dy) = (point.x - batch.x[i], point.y - batch.y[i]);
            let square = dx * dx + dy * dy;
            if square > 0.0 && batch.weight[i] > 0.0 {
                let distance = square.sqrt();
                let softened = if square < 1.0 {
                    distance.sqrt()
                } else {
                    distance
                };
                let factor = (batch.weight[i] / softened) / distance;
                sum.x += dx * factor;
                sum.y += dy * factor;
            }
        }
    }
    sum
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ForceWindow {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

impl ForceWindow {
    const FIRST: Self = Self {
        left: 0,
        top: 0,
        right: 4,
        bottom: 4,
    };

    fn inner(self, point: Point, cell: f32) -> Self {
        let x = point.x / cell;
        let y = point.y / cell;
        // At theta = 1 the next level subdivides the unvisited box.
        Self {
            left: (x - 1.0).max(self.left as f32) as usize,
            top: (y - 1.0).max(self.top as f32) as usize,
            right: self.right - (self.right as f32 - x - 1.0).max(0.0) as usize,
            bottom: self.bottom - (self.bottom as f32 - y - 1.0).max(0.0) as usize,
        }
    }

    fn subdivide(self) -> Self {
        Self {
            left: 2 * self.left,
            top: 2 * self.top,
            right: 2 * self.right,
            bottom: 2 * self.bottom,
        }
    }

    fn interior_key(self, inner: Self) -> Option<usize> {
        let x = inner.left - self.left;
        let y = inner.top - self.top;
        (self.right - self.left == 6
            && self.bottom - self.top == 6
            && inner.right - inner.left == 3
            && inner.bottom - inner.top == 3
            && (1..=2).contains(&x)
            && (1..=2).contains(&y))
        .then(|| (x - 1) + 2 * (y - 1))
    }
}

#[inline(always)]
fn level_force(
    grid: &Grid,
    point: Point,
    strength: f32,
    outer: ForceWindow,
    inner: ForceWindow,
) -> Point {
    let ForceWindow {
        left,
        top,
        right,
        bottom,
    } = outer;
    let ForceWindow {
        left: inner_left,
        top: inner_top,
        right: inner_right,
        bottom: inner_bottom,
    } = inner;
    let mut level_force = Point::default();
    if let Some(key) = outer.interior_key(inner) {
        return interior_force(grid, point, strength, inner_left + 1, inner_top + 1, key);
    } else {
        let mut add = |col, row| {
            let force = grid.repel(col, row, point, strength);
            level_force.x += force.x;
            level_force.y += force.y;
        };
        // The WebGL shader sums the four bands in this order.
        let rows = (bottom - inner_top).max(inner_bottom - top).min(12);
        let cols = (inner_right - left).max(right - inner_left).min(12);
        let strip = (inner_left - left)
            .max(inner_top - top)
            .max(right - inner_right)
            .max(bottom - inner_bottom)
            .min(4);
        for i in 0..rows.max(cols) {
            for j in 0..strip {
                if left + j < inner_left && inner_top + i < bottom {
                    add(left + j, inner_top + i);
                }
                if left + i < inner_right && top + j < inner_top {
                    add(left + i, top + j);
                }
                if inner_right + j < right && top + i < inner_bottom {
                    add(inner_right + j, top + i);
                }
                if inner_left + i < right && inner_bottom + j < bottom {
                    add(inner_left + i, inner_bottom + j);
                }
            }
        }
    }
    level_force
}

#[inline(always)]
fn interior_force(
    grid: &Grid,
    point: Point,
    strength: f32,
    col: usize,
    row: usize,
    key: usize,
) -> Point {
    if let Some(batches) = grid
        .windows
        .as_ref()
        .and_then(|w| w.get(col, row, grid.side))
    {
        return repel_batches(batches, point);
    }
    let left = (col & !1) - 2;
    let top = (row & !1) - 2;
    if grid.side > CACHED_WINDOW_MAX_SIDE {
        let window = grid.occupied_window(left, top);
        return repel_sparse_window(
            grid,
            &window,
            window.offsets(key),
            window.ordered_visits(key),
            point,
            strength,
        );
    }
    let mut sum = Point::default();
    for &(col, row) in &INTERIOR_WINDOWS[key] {
        let force = grid.repel(left + col, top + row, point, strength);
        sum.x += force.x;
        sum.y += force.y;
    }
    sum
}

// Only used when the points are inside the central cells of the 4 by 4 grid.
// Away from integer coordinates, the next window is always a 3 by 3 region
// centered on the point's cell. This margin exceeds the rounding error in
// the Float32 window arithmetic at every power-of-two scale.
const WINDOW_MARGIN: f32 = 1.0 / 1024.0;

#[inline]
fn regular_cell(position: f32) -> Option<usize> {
    let cell = position as usize;
    let fraction = position - cell as f32;
    (WINDOW_MARGIN..=1.0 - WINDOW_MARGIN)
        .contains(&fraction)
        .then_some(cell)
}

fn push_regular(point: Point, noise: Point, strength: f32, grids: &[Grid]) -> Option<Point> {
    let x = regular_cell(point.x)?;
    let y = regular_cell(point.y)?;
    let mut sum = Point::default();
    for grid in grids {
        let col = x >> grid.shift;
        let row = y >> grid.shift;
        let key = (col & 1) + 2 * (row & 1);
        let force = interior_force(grid, point, strength, col, row, key);
        sum.x += force.x;
        sum.y += force.y;
    }
    Some(finish_push(point, noise, strength, grids, sum))
}

#[cfg(test)]
fn push(point: Point, noise: Point, strength: f32, grids: &[Grid]) -> Point {
    push_from(
        point,
        noise,
        strength,
        grids,
        ForceWindow::FIRST,
        Point::default(),
    )
}

fn push_from(
    point: Point,
    noise: Point,
    strength: f32,
    grids: &[Grid],
    mut window: ForceWindow,
    mut result: Point,
) -> Point {
    for grid in grids {
        let inner = window.inner(point, grid.cell);
        let force = level_force(grid, point, strength, window, inner);
        result.x += force.x;
        result.y += force.y;
        window = inner.subdivide();
    }
    finish_push(point, noise, strength, grids, result)
}

#[inline]
fn finish_push(
    point: Point,
    noise: Point,
    strength: f32,
    grids: &[Grid],
    mut result: Point,
) -> Point {
    let finest = &grids[grids.len() - 1];
    let col = (point.x as usize).min(finest.side - 1);
    let row = (point.y as usize).min(finest.side - 1);
    let own = finest.repel(col, row, point, strength);
    result.x += own.x + own.x * noise.x;
    result.y += own.y + own.y * noise.y;
    result
}

// A stable counting pass groups nearby nodes before each independent repulsion pass.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn central_grid_can_be_skipped_without_changing_the_force() {
        let points = [
            Point {
                x: 2048.5,
                y: 2048.5,
            },
            Point {
                x: 6143.5,
                y: 6143.5,
            },
            Point {
                x: 4096.0,
                y: 4096.0,
            },
            Point {
                x: 2048.5,
                y: 6143.5,
            },
            Point {
                x: 4999.0,
                y: 4055.0,
            },
        ];
        assert!(central_cells_only(&points));
        assert!(!central_cells_only(&[Point {
            x: 2048.0,
            y: 4096.0
        }]));

        let samples: Vec<_> = points
            .iter()
            .map(|&point| Sample {
                col: point.x as u16,
                row: point.y as u16,
                point,
            })
            .collect();
        let mut grids: Vec<_> = (2..=LEVELS).map(Grid::new).collect();
        for grid in &mut grids {
            grid.rebuild(&samples, 0.7);
        }
        let noise = Point {
            x: 0.000002,
            y: -0.000001,
        };
        for point in points {
            let exact = push(point, noise, 0.7, &grids);
            let window = ForceWindow::FIRST.inner(point, SPACE / 4.0).subdivide();
            let skipped = push_from(point, noise, 0.7, &grids[1..], window, Point::default());
            assert_eq!(exact.x.to_bits(), skipped.x.to_bits());
            assert_eq!(exact.y.to_bits(), skipped.y.to_bits());
        }
    }

    #[test]
    fn simd_batches_match_the_scalar_force_addition_order() {
        let point = Point {
            x: 4096.0,
            y: 4080.0,
        };
        let strength = 0.134;
        let masses = [
            Mass {
                x: 4088.0,
                y: 4084.0,
                count: 121,
            },
            Mass {
                x: 4096.0,
                y: 4080.0,
                count: 1,
            },
            Mass {
                x: 4096.25,
                y: 4080.375,
                count: 2,
            },
            Mass {
                x: 4200.0,
                y: 4900.0,
                count: 40,
            },
            Mass {
                x: 4089.0,
                y: 4096.0,
                count: 3,
            },
            Mass {
                x: 4200.0,
                y: 4079.1,
                count: 241,
            },
        ];
        let mut expected = Point::default();
        let mut batches = [MassBatch::default(), MassBatch::default()];
        for (index, mass) in masses.into_iter().enumerate() {
            let force = repel(mass, point, strength);
            expected.x += force.x;
            expected.y += force.y;
            let batch = &mut batches[index / 4];
            let lane = index % 4;
            batch.x[lane] = mass.x;
            batch.y[lane] = mass.y;
            batch.weight[lane] = strength * mass.count as f32;
        }
        let actual = repel_batches(&batches, point);
        assert_eq!(actual.x.to_bits(), expected.x.to_bits());
        assert_eq!(actual.y.to_bits(), expected.y.to_bits());
    }

    #[test]
    fn rebuilding_a_sparse_grid_discards_previous_cells() {
        let mut grid = Grid::new(10);
        let sample = |x: u16, y: u16| Sample {
            point: Point {
                x: f32::from(x),
                y: f32::from(y),
            },
            col: x,
            row: y,
        };
        grid.rebuild(&[sample(17, 17), sample(25, 17)], 1.0);
        assert_eq!(grid.at(2, 2).count, 1);
        grid.rebuild(&[sample(25, 17)], 1.0);
        assert_eq!(grid.at(2, 2).count, 0);
        assert_eq!(grid.at(3, 2).count, 1);
        let window = grid.occupied_window(0, 0);
        assert_eq!(window.cells & (1 << (2 * 8 + 2)), 0);
        assert_eq!(window.at(&grid, 3, 2).count, 1);
    }

    #[test]
    fn sparse_windows_follow_tile_boundaries() {
        let level = CACHED_WINDOW_MAX_SIDE.ilog2() as usize + 1;
        let mut grid = Grid::new(level);
        let limit = grid.side;
        let samples = (0..16).chain(limit - 16..limit).flat_map(|row| {
            (0..16)
                .chain(limit - 16..limit)
                .filter(move |&col| (17 * row + 7 * col) % 5 < 2)
                .map(move |col| {
                    let x = ((col << (LEVELS - level)) + 1) as u16;
                    let y = ((row << (LEVELS - level)) + 1) as u16;
                    Sample {
                        point: Point {
                            x: f32::from(x),
                            y: f32::from(y),
                        },
                        col: x,
                        row: y,
                    }
                })
        });
        grid.rebuild(&samples.collect::<Vec<_>>(), 1.0);
        let origins = [0, 2, 4, 6, limit - 12, limit - 10, limit - 8, limit - 6];
        for top in origins {
            for left in origins {
                let window = grid.occupied_window(left, top);
                for row in 0..6 {
                    for col in 0..6 {
                        let reference = grid.at(left + col, top + row);
                        let direct = window.at(&grid, col, row);
                        let occupied = window.cells & (1 << (8 * row + col)) != 0;
                        assert_eq!(occupied, reference.count != 0);
                        assert_eq!(direct.count, reference.count);
                        assert_eq!(direct.x.to_bits(), reference.x.to_bits());
                        assert_eq!(direct.y.to_bits(), reference.y.to_bits());
                    }
                }
            }
        }
    }

    #[test]
    fn regular_windows_match_float_bounds_across_central_cells() {
        let start = SPACE as usize / 4;
        let end = SPACE as usize * 3 / 4;
        for coordinate in start..end {
            for offset in [WINDOW_MARGIN, 1.0 - WINDOW_MARGIN] {
                let position = coordinate as f32 + offset;
                assert_eq!(regular_cell(position), Some(coordinate));
                let point = Point {
                    x: position,
                    y: position,
                };
                let mut outer = ForceWindow::FIRST;
                for level in 2..=LEVELS {
                    let cell = coordinate >> (LEVELS - level);
                    let inner = outer.inner(point, SPACE / (1 << level) as f32);
                    assert_eq!(inner.left, cell - 1);
                    assert_eq!(inner.right, cell + 2);
                    if level > 2 {
                        assert_eq!(outer.left, (cell & !1) - 2);
                        assert_eq!(outer.interior_key(inner), Some(3 * (cell & 1)));
                    }
                    outer = inner.subdivide();
                }
            }
        }
    }
}
