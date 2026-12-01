use super::{Link, Point, advance, spring_point};
use rayon::prelude::*;
use std::arch::aarch64::*;
use std::ops::Range;

const BLOCK: usize = 512;

struct Steps {
    targets: [u32; 4],
    rest: [f32; 4],
    minimum: [f32; 4],
    strength: [f32; 4],
    bias: [f32; 4],
}

struct Batch {
    indices: [usize; 4],
    steps: Range<usize>,
}

struct Block {
    batches: Vec<Batch>,
    empty: Vec<Range<usize>>,
    scalar: Vec<(usize, Vec<Link>)>,
}

pub(super) struct Plan {
    blocks: Vec<Block>,
    steps: Vec<Steps>,
}

impl Plan {
    pub(super) fn new(mut rows: Vec<Vec<Link>>) -> Self {
        let mut steps = Vec::new();
        let blocks = rows
            .chunks_mut(BLOCK)
            .map(|rows| {
                let mut empty = Vec::new();
                let mut first = 0;
                for same in rows.chunk_by(|a, b| a.is_empty() == b.is_empty()) {
                    if same[0].is_empty() {
                        empty.push(first..first + same.len());
                    }
                    first += same.len();
                }
                let mut sorted: Vec<_> = (0..rows.len()).filter(|&i| !rows[i].is_empty()).collect();
                sorted.sort_unstable_by_key(|&i| rows[i].len());
                let mut batches = Vec::new();
                let mut scalar = Vec::new();
                for group in sorted.chunk_by(|&a, &b| rows[a].len() == rows[b].len()) {
                    let length = rows[group[0]].len();
                    let mut sets = group.chunks_exact(4);
                    for indices in &mut sets {
                        let indices: [usize; 4] = indices.try_into().unwrap();
                        let first = steps.len();
                        for i in 0..length {
                            let links = indices.map(|index| &rows[index][i]);
                            steps.push(Steps {
                                targets: links.map(|link| link.target as u32),
                                rest: links.map(|link| link.rest),
                                minimum: links.map(|link| link.rest * 0.99),
                                strength: links.map(|link| link.strength),
                                bias: links.map(|link| link.bias),
                            });
                        }
                        batches.push(Batch {
                            indices,
                            steps: first..steps.len(),
                        });
                    }
                    scalar.extend_from_slice(sets.remainder());
                }
                let scalar = scalar
                    .into_iter()
                    .map(|i| (i, std::mem::take(&mut rows[i])))
                    .collect();
                Block {
                    batches,
                    empty,
                    scalar,
                }
            })
            .collect();
        Self { blocks, steps }
    }

    pub(super) fn apply(&self, points: &[Point], output: &mut [Point], spring: f32) {
        output
            .par_chunks_mut(BLOCK)
            .zip(&self.blocks)
            .enumerate()
            .for_each(|(block, (output, job))| {
                let first = block * BLOCK;
                for batch in &job.batches {
                    let starts = batch.indices.map(|index| points[first + index]);
                    let positions =
                        advance_batch(starts, &self.steps[batch.steps.clone()], points, spring);
                    for (index, position) in batch.indices.into_iter().zip(positions) {
                        output[index] = position;
                    }
                }
                for empty in &job.empty {
                    let source = &points[first + empty.start..first + empty.end];
                    for (to, p) in output[empty.clone()].iter_mut().zip(source) {
                        // Earlier force passes already clamped these points.
                        // Adding positive zero also preserves the original signed-zero behavior.
                        *to = Point {
                            x: p.x + 0.0,
                            y: p.y + 0.0,
                        };
                    }
                }
                for (index, row) in &job.scalar {
                    let source = first + *index;
                    output[*index] = spring_point(points[source], row, points, spring);
                }
            });
    }
}

fn advance_batch(
    mut starts: [Point; 4],
    steps: &[Steps],
    points: &[Point],
    spring: f32,
) -> [Point; 4] {
    let mut x = [0.0; 4];
    let mut y = [0.0; 4];
    // The point and parameter arrays hold four initialized Float32 lanes.
    // Each lane follows its spring row from start to finish in the original order.
    unsafe {
        let px = vld1q_f32(starts.map(|point| point.x).as_ptr());
        let py = vld1q_f32(starts.map(|point| point.y).as_ptr());
        let mut vx = vdupq_n_f32(0.0);
        let mut vy = vx;
        for step in steps {
            let targets = step.targets.map(|i| points[i as usize]);
            let dx = vsubq_f32(
                vld1q_f32(targets.map(|point| point.x).as_ptr()),
                vaddq_f32(px, vx),
            );
            let dy = vsubq_f32(
                vld1q_f32(targets.map(|point| point.y).as_ptr()),
                vaddq_f32(py, vy),
            );
            let square = vaddq_f32(vmulq_f32(dx, dx), vmulq_f32(dy, dy));
            let distance = vmaxnmq_f32(vsqrtq_f32(square), vld1q_f32(step.minimum.as_ptr()));
            let force = vdivq_f32(vsubq_f32(distance, vld1q_f32(step.rest.as_ptr())), distance);
            let force = vmulq_f32(
                vmulq_f32(
                    vmulq_n_f32(force, spring),
                    vld1q_f32(step.strength.as_ptr()),
                ),
                vld1q_f32(step.bias.as_ptr()),
            );
            vx = vaddq_f32(vx, vmulq_f32(dx, force));
            vy = vaddq_f32(vy, vmulq_f32(dy, force));
        }
        vst1q_f32(x.as_mut_ptr(), vx);
        vst1q_f32(y.as_mut_ptr(), vy);
    }
    for ((point, x), y) in starts.iter_mut().zip(x).zip(y) {
        advance(point, Point { x, y });
    }
    starts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_packets_preserve_each_rows_rounding_and_order() {
        let count = BLOCK + 19;
        let mut points: Vec<_> = (0..count)
            .map(|i| Point {
                x: ((29 * i) % 8192) as f32,
                y: ((131 * i) % 8192) as f32,
            })
            .collect();
        points[0] = Point { x: -0.0, y: 8192.0 };
        let rows: Vec<Vec<Link>> = (0..count)
            .map(|i| {
                (0..i % 7)
                    .map(|step| Link {
                        target: (i + step * 31) % count,
                        bias: 0.2 + (step % 3) as f32 * 0.1,
                        strength: 0.35 + ((i + step) % 6) as f32 * 0.06,
                        rest: 5.0 + ((i * (step + 1)) % 10) as f32 * 0.1,
                    })
                    .collect()
            })
            .collect();
        let spring = 1.7 * 0.41;
        let expected: Vec<_> = rows
            .iter()
            .zip(&points)
            .map(|(row, &p)| spring_point(p, row, &points, spring))
            .collect();
        let mut result = vec![Point::default(); count];
        Plan::new(rows).apply(&points, &mut result, spring);
        for (actual, expected) in result.iter().zip(expected) {
            assert_eq!(actual.x.to_bits(), expected.x.to_bits());
            assert_eq!(actual.y.to_bits(), expected.y.to_bits());
        }
    }
}
