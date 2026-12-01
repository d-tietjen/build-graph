use super::{Grid, MassBatch, OccupiedWindow, Point, next_mass};
use std::arch::x86_64::*;

#[inline]
pub(super) fn repel_batches(batches: &[MassBatch], point: Point) -> Point {
    // SSE2 is part of the x86-64 baseline. Each load reads four initialized floats.
    unsafe {
        let px = _mm_set1_ps(point.x);
        let py = _mm_set1_ps(point.y);
        let mut sum = _mm_setzero_ps();
        for batch in batches {
            let dx = _mm_sub_ps(px, _mm_loadu_ps(batch.x.as_ptr()));
            let dy = _mm_sub_ps(py, _mm_loadu_ps(batch.y.as_ptr()));
            sum = accumulate_four(sum, dx, dy, _mm_loadu_ps(batch.weight.as_ptr()));
        }
        point_from_sum(sum)
    }
}

#[inline]
pub(super) fn repel_sparse_batches(
    grid: &Grid,
    window: &OccupiedWindow,
    offsets: &[u8; 27],
    visits: &mut u32,
    point: Point,
    strength: f32,
) -> Point {
    // Consume complete batches; the caller handles any remaining cells in order.
    unsafe {
        let px = _mm_set1_ps(point.x);
        let py = _mm_set1_ps(point.y);
        let strength = _mm_set1_ps(strength);
        let mut sum = _mm_setzero_ps();
        for _ in 0..visits.count_ones() / 4 {
            let [a, b, c, d] = std::array::from_fn(|_| next_mass(grid, window, offsets, visits));
            let dx = _mm_sub_ps(px, _mm_setr_ps(a.x, b.x, c.x, d.x));
            let dy = _mm_sub_ps(py, _mm_setr_ps(a.y, b.y, c.y, d.y));
            let counts = _mm_setr_ps(
                a.count as f32,
                b.count as f32,
                c.count as f32,
                d.count as f32,
            );
            sum = accumulate_four(sum, dx, dy, _mm_mul_ps(strength, counts));
        }
        point_from_sum(sum)
    }
}

#[inline(always)]
unsafe fn point_from_sum(sum: __m128) -> Point {
    unsafe {
        Point {
            x: _mm_cvtss_f32(sum),
            y: _mm_cvtss_f32(_mm_shuffle_ps::<0x55>(sum, sum)),
        }
    }
}

#[inline(always)]
unsafe fn accumulate_four(sum: __m128, dx: __m128, dy: __m128, weights: __m128) -> __m128 {
    unsafe {
        let square = _mm_add_ps(_mm_mul_ps(dx, dx), _mm_mul_ps(dy, dy));
        let distance = _mm_sqrt_ps(square);
        let near = _mm_cmplt_ps(square, _mm_set1_ps(1.0));
        let softened = if _mm_movemask_ps(near) == 0 {
            distance
        } else {
            _mm_or_ps(
                _mm_and_ps(near, _mm_sqrt_ps(distance)),
                _mm_andnot_ps(near, distance),
            )
        };
        let scale = _mm_div_ps(_mm_div_ps(weights, softened), distance);
        let zero = _mm_setzero_ps();
        let active = _mm_and_ps(_mm_cmpgt_ps(square, zero), _mm_cmpgt_ps(weights, zero));
        let force_x = _mm_and_ps(active, _mm_mul_ps(dx, scale));
        let force_y = _mm_and_ps(active, _mm_mul_ps(dy, scale));
        let lo = _mm_unpacklo_ps(force_x, force_y);
        let hi = _mm_unpackhi_ps(force_x, force_y);

        // The low lanes hold XY. Add one cell at a time in the scalar order.
        let sum = _mm_add_ps(sum, lo);
        let sum = _mm_add_ps(sum, _mm_movehl_ps(lo, lo));
        let sum = _mm_add_ps(sum, hi);
        _mm_add_ps(sum, _mm_movehl_ps(hi, hi))
    }
}
